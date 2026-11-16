//! Stage 3 portable state-transition contract compiler, verifier, simulator,
//! merge checker, and host adapters (`transition-ir/v1`).
//!
//! Mirrors `decl-ts/src/transition.ts` 1:1 on wire format, diagnostics, phase
//! ordering, canonical SHA-256 hashing, structural diffs, views, incremental
//! invariant evaluation, trace verification, and 3-way merge conflict handling,
//! while remaining completely isolated from `crate::parse` and `tree_sitter`.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::rc::Rc;

use indexmap::IndexMap;
use num_bigint::BigInt;
use sha2::{Digest, Sha256};

use crate::ast::TypeAst;
use crate::core_model::{
    compile_model, core_value_to_json, CompileOptions, CompiledModel, CoreInput, CoreValue,
    EvaluateOptions, EvaluateResult, ModelSummary, PathSeg, SchemaIssue, StaticDependencyGraph,
};
use crate::ir::{
    as_non_empty_str, canonical_float, enc_scalar, field_map, get_field, ir_decl_to_json,
    ir_expr_to_json, ir_member_to_json, ir_tail_to_json, ir_type_to_json, serialize_ir,
    validate_ir_envelope, validate_json_rfc8259, CoreDiagnostic, IrArrItem, IrBound, IrDecl,
    IrDeclBody, IrDecoder, IrElseTail, IrEnvelope, IrExpr, IrForClause, IrMatchArm, IrMember,
    IrMemberBody, IrModule, IrObjEntry, IrScalar, IrSeverity, IrTemplatePart, IrType, IrTypedParam,
    IR_VERSION,
};
use crate::schema::{
    assert_rule as schema_assert_rule, bigint_to_exact_f64, find_schema_named, resolve_ir_refs,
    when_rule as schema_when_rule, AssertTail, DiagnosticDef, DimensionSpec, FromCoreValue,
    HostKindTag, IntoCoreValue, MatchTypeTarget, RuleItem, SchemaExpr, SchemaType, UnitSpec,
};
use crate::semantics::{
    cmp_path, dot_spellable, js_num_str, json_str, parse_path, path_str, read_json, seg_text, RTk,
    Seg, SegPath, Value, RT,
};

/// Portable transition IR format version (`"1.0"`).
pub const TRANSITION_IR_VERSION: &str = "1.0";

const JS_MAX_SAFE_INT: i128 = 9_007_199_254_740_991;
const JS_MIN_SAFE_INT: i128 = -9_007_199_254_740_991;
const MAX_CACHE_ENTRIES: usize = 4096;

// ---------------- Phases, issues & deterministic sorting ----------------

/// Ordered evaluation phases of a Stage 3 state transition contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransitionPhase {
    /// Transition IR decoding, wire structure checks, or extension policy.
    Ir,
    /// Static contract compilation (model linking, identities, views, dispatch union).
    Compile,
    /// Validation and materialization of the `before` state snapshot.
    BeforeState,
    /// Event binding, tag dispatch, or event schema validation.
    Event,
    /// Transition precondition assertion evaluation.
    Precondition,
    /// Transition deterministic `compute()` evaluation or kind mismatch.
    Compute,
    /// Validation and materialization of the `after` state snapshot (including refs/derived).
    AfterState,
    /// Persistent entity identity indexing or duplicate key detection (`E6001`).
    Identity,
    /// Relational frame constraint violation (unmentioned field, add, or remove).
    Frame,
    /// Cross-snapshot entity invariant (`immutable`, `monotonic`, `on_*`).
    EntityInvariant,
    /// Transition postcondition or functional determinism mismatch.
    Postcondition,
    /// Global state invariant (`state_invariants`).
    StateInvariant,
}

impl TransitionPhase {
    /// Canonical lowercase wire string for this phase.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ir => "ir",
            Self::Compile => "compile",
            Self::BeforeState => "before_state",
            Self::Event => "event",
            Self::Precondition => "precondition",
            Self::Compute => "compute",
            Self::AfterState => "after_state",
            Self::Identity => "identity",
            Self::Frame => "frame",
            Self::EntityInvariant => "entity_invariant",
            Self::Postcondition => "postcondition",
            Self::StateInvariant => "state_invariant",
        }
    }

    /// Parse a canonical wire phase string.
    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "ir" => Some(Self::Ir),
            "compile" => Some(Self::Compile),
            "before_state" => Some(Self::BeforeState),
            "event" => Some(Self::Event),
            "precondition" => Some(Self::Precondition),
            "compute" => Some(Self::Compute),
            "after_state" => Some(Self::AfterState),
            "identity" => Some(Self::Identity),
            "frame" => Some(Self::Frame),
            "entity_invariant" => Some(Self::EntityInvariant),
            "postcondition" => Some(Self::Postcondition),
            "state_invariant" => Some(Self::StateInvariant),
            _ => None,
        }
    }

    fn order(self) -> u8 {
        match self {
            Self::Ir => 0,
            Self::Compile => 1,
            Self::BeforeState => 2,
            Self::Event => 3,
            Self::Precondition => 4,
            Self::Compute => 5,
            Self::AfterState => 6,
            Self::Identity => 7,
            Self::Frame => 8,
            Self::EntityInvariant => 9,
            Self::Postcondition => 10,
            Self::StateInvariant => 11,
        }
    }
}

/// Persistent entity reference attached to a [`TransitionIssue`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EntityIssueRef {
    /// Entity record type name (`type` on wire).
    pub entity_type: String,
    /// Canonical formatted entity key (`key` on wire).
    pub key: String,
}

/// Structured Stage 3 diagnostic or violation issue aligned with the wire schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransitionIssue {
    /// Lifecycle phase in which the issue originated.
    pub phase: TransitionPhase,
    /// Optional Decl error code (e.g., `E1001`, `E4001`, `E4013`, `E5008`, `E6001`, `E6002`).
    pub code: Option<String>,
    /// Optional rule/diagnostic identifier (e.g., `Contract.Transition.rule`).
    pub id: Option<String>,
    /// Diagnostic severity (`error`, `warn`, or `info`).
    pub severity: IrSeverity,
    /// Human-readable message.
    pub message: String,
    /// Scoped runtime path (`$`, `before.x`, `after.x`, `event.x`, `$.transitions[0]`).
    pub path: String,
    /// Canonical model declaration path relative to document root (`$` or `$.x`).
    pub decl_path: String,
    /// Optional `before` snapshot path for cross-snapshot issues.
    pub before_path: Option<String>,
    /// Optional `after` snapshot path for cross-snapshot issues.
    pub after_path: Option<String>,
    /// Optional event path.
    pub event_path: Option<String>,
    /// Optional entity reference `{ type, key }`.
    pub entity: Option<EntityIssueRef>,
}

/// Error raised by fail-closed builders, adapters, or compilers on Stage 3 errors.
#[derive(Debug, Clone)]
pub struct TransitionError {
    /// Sorted list of diagnostics/issues that caused the error.
    pub issues: Vec<TransitionIssue>,
    /// Formatted primary error message.
    pub message: String,
}

impl TransitionError {
    /// Construct a [`TransitionError`] from a list of issues (sorting and deduplicating them).
    pub fn new(issues: Vec<TransitionIssue>) -> Self {
        let sorted = sort_transition_issues(&issues);
        let msg = sorted
            .iter()
            .find(|i| i.severity == IrSeverity::Error)
            .or_else(|| sorted.first())
            .map_or_else(
                || "transition error".to_string(),
                |i| format!("[{}] {}: {}", i.phase.as_str(), i.path, i.message),
            );
        Self {
            issues: sorted,
            message: msg,
        }
    }
}

impl fmt::Display for TransitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TransitionError {}

fn make_issue(
    phase: TransitionPhase,
    severity: IrSeverity,
    message: impl Into<String>,
    path: impl Into<String>,
    decl_path: impl Into<String>,
) -> TransitionIssue {
    let dp: String = decl_path.into();
    TransitionIssue {
        phase,
        code: None,
        id: None,
        severity,
        message: message.into(),
        path: path.into(),
        decl_path: if dp.is_empty() { "$".into() } else { dp },
        before_path: None,
        after_path: None,
        event_path: None,
        entity: None,
    }
}

fn parse_issue_segs(raw: &str) -> SegPath {
    if raw.is_empty() || raw == "$" {
        return vec![Seg::Name(Rc::from("$"))];
    }
    let root = if raw.starts_with('$') {
        "$"
    } else {
        let end = raw
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        if end > 0 {
            &raw[..end]
        } else {
            "$"
        }
    };
    parse_path(raw, root)
        .unwrap_or_else(|_| vec![Seg::Name(Rc::from("$")), Seg::Key(Rc::from(raw))])
}

fn normalize_model_decl_path(raw_path: &str, strip_root: Option<&str>) -> String {
    if raw_path.is_empty() {
        return "$".into();
    }
    match parse_path(raw_path, "$") {
        Ok(segs) => {
            if let Some(sr) = strip_root {
                if !segs.is_empty() && seg_text(&segs[0]) == sr {
                    let mut out = Vec::with_capacity(segs.len());
                    out.push(Seg::Name(Rc::from("$")));
                    out.extend(segs.into_iter().skip(1));
                    return path_str(&out, None);
                }
            }
            path_str(&segs, None)
        }
        Err(_) => raw_path.to_string(),
    }
}

fn scope_path_from_decl_path(scope: Option<&str>, decl_path: &str) -> String {
    let Some(sc) = scope else {
        return if decl_path.is_empty() {
            "$".into()
        } else {
            decl_path.to_string()
        };
    };
    if decl_path.is_empty() || decl_path == "$" {
        return sc.to_string();
    }
    if let Some(rest) = decl_path.strip_prefix("$.") {
        format!("{sc}.{rest}")
    } else if decl_path.starts_with("$[") {
        format!("{sc}{}", &decl_path[1..])
    } else {
        format!("{sc}.{decl_path}")
    }
}

/// Deduplicate and deterministically sort [`TransitionIssue`] entries matching TS `sortTransitionIssues`.
pub fn sort_transition_issues(issues: &[TransitionIssue]) -> Vec<TransitionIssue> {
    let mut seen = HashSet::new();
    let mut deduped = Vec::with_capacity(issues.len());
    for iss in issues {
        let ent_key = iss
            .entity
            .as_ref()
            .map(|e| format!("{}:{}", e.entity_type, e.key))
            .unwrap_or_default();
        let dedup_key = (
            iss.phase.as_str(),
            iss.code.as_deref().unwrap_or(""),
            iss.id.as_deref().unwrap_or(""),
            iss.severity.as_str(),
            iss.path.as_str(),
            iss.decl_path.as_str(),
            iss.before_path.as_deref().unwrap_or(""),
            iss.after_path.as_deref().unwrap_or(""),
            iss.event_path.as_deref().unwrap_or(""),
            ent_key,
            iss.message.as_str(),
        );
        let key_str = format!(
            "{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}",
            dedup_key.0,
            dedup_key.1,
            dedup_key.2,
            dedup_key.3,
            dedup_key.4,
            dedup_key.5,
            dedup_key.6,
            dedup_key.7,
            dedup_key.8,
            dedup_key.9,
            dedup_key.10,
        );
        if seen.insert(key_str) {
            deduped.push(iss.clone());
        }
    }
    deduped.sort_by(|a, b| {
        a.phase
            .order()
            .cmp(&b.phase.order())
            .then_with(|| cmp_path(&parse_issue_segs(&a.path), &parse_issue_segs(&b.path)))
            .then_with(|| {
                a.id.as_deref()
                    .unwrap_or("")
                    .cmp(b.id.as_deref().unwrap_or(""))
            })
            .then_with(|| a.message.cmp(&b.message))
    });
    deduped
}

fn has_error_issues(issues: &[TransitionIssue]) -> bool {
    issues.iter().any(|i| i.severity == IrSeverity::Error)
}

fn slice_issues(
    issues: Vec<TransitionIssue>,
) -> (
    Vec<TransitionIssue>,
    Vec<TransitionIssue>,
    Vec<TransitionIssue>,
    Vec<TransitionIssue>,
) {
    let sorted = sort_transition_issues(&issues);
    let errors = sorted
        .iter()
        .filter(|i| i.severity == IrSeverity::Error)
        .cloned()
        .collect();
    let warnings = sorted
        .iter()
        .filter(|i| i.severity == IrSeverity::Warn)
        .cloned()
        .collect();
    let infos = sorted
        .iter()
        .filter(|i| i.severity == IrSeverity::Info)
        .cloned()
        .collect();
    (sorted, errors, warnings, infos)
}

fn core_diag_to_phase_issue(
    d: &CoreDiagnostic,
    phase: TransitionPhase,
    strip_root: Option<&str>,
    scope: Option<&str>,
    id_override: Option<String>,
    entity: Option<EntityIssueRef>,
) -> TransitionIssue {
    let decl_path = normalize_model_decl_path(&d.path, strip_root);
    let path = scope_path_from_decl_path(scope, &decl_path);
    TransitionIssue {
        phase,
        code: d.code.clone(),
        id: id_override.or_else(|| d.id.clone()),
        severity: d.severity,
        message: d.message.clone(),
        path,
        decl_path: decl_path.clone(),
        before_path: if scope == Some("before") {
            Some(decl_path.clone())
        } else {
            None
        },
        after_path: if scope == Some("after") {
            Some(decl_path.clone())
        } else {
            None
        },
        event_path: if scope == Some("event") {
            Some(decl_path)
        } else {
            None
        },
        entity,
    }
}

fn format_path_member(base: &str, field: &str) -> String {
    if dot_spellable(field) {
        format!("{base}.{field}")
    } else {
        format!("{base}[{}]", json_str(field))
    }
}

fn append_seg_path(segs: &[Seg], seg: Seg) -> SegPath {
    let mut next = segs.to_vec();
    next.push(seg);
    next
}

// ---------------- Canonical JSON & State Hashing ----------------

/// Serialize a [`CoreValue`] with lexicographically sorted object keys matching TS `canonicalCoreValueToJson`.
fn canonical_core_value_to_json(val: &CoreValue) -> Result<String, String> {
    match val {
        CoreValue::Null => Ok("null".into()),
        CoreValue::Bool(b) => Ok(if *b { "true" } else { "false" }.into()),
        CoreValue::Int(i) => Ok(i.to_string()),
        CoreValue::Float(f) => {
            if !f.is_finite() {
                return Err("non-finite number in stateHash".into());
            }
            canonical_float(if *f == 0.0 { 0.0 } else { *f })
        }
        CoreValue::Str(s) => Ok(json_str(s)),
        CoreValue::Array(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for it in items {
                parts.push(canonical_core_value_to_json(it)?);
            }
            Ok(format!("[{}]", parts.join(",")))
        }
        CoreValue::Object(entries) => {
            let mut sorted: Vec<(&str, &CoreValue)> =
                entries.iter().map(|(k, v)| (k.as_str(), v)).collect();
            sorted.sort_by(|a, b| a.0.cmp(b.0));
            let mut parts = Vec::with_capacity(sorted.len());
            for (k, v) in sorted {
                parts.push(format!(
                    "{}:{}",
                    json_str(k),
                    canonical_core_value_to_json(v)?
                ));
            }
            Ok(format!("{{{}}}", parts.join(",")))
        }
    }
}

fn sha256_hex(text: &str) -> String {
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    let bytes = h.finalize();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Compute the deterministic lowercase SHA-256 hex digest of a state snapshot.
///
/// When `contract` is `Some`, `state` is first normalized, derived-evaluated, and validated
/// through the contract's `state_model` before canonical sorted-key serialization and hashing.
pub fn state_hash(
    state: impl IntoCoreValue,
    contract: Option<&CompiledTransition>,
) -> Result<String, TransitionError> {
    if let Some(c) = contract {
        return c.state_hash(state);
    }
    let core = state.into_core_value();
    let json = canonical_core_value_to_json(&core).map_err(|msg| {
        let mut iss = make_issue(
            TransitionPhase::AfterState,
            IrSeverity::Error,
            msg,
            "$",
            "$",
        );
        iss.code = Some("E4001".into());
        TransitionError::new(vec![iss])
    })?;
    Ok(sha256_hex(&json))
}

// ---------------- Transition IR Wire Types & Codec ----------------

/// Scoping mode for persistent entity identity keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdentityScope {
    /// Key is globally unique across the entire state snapshot.
    Universe,
    /// Key is scoped under the enclosing ancestor entity (`<parent_key><sep><local_key>`).
    Parent,
}

impl IdentityScope {
    /// Wire string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Universe => "universe",
            Self::Parent => "parent",
        }
    }

    /// Parse a wire string representation.
    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "universe" => Some(Self::Universe),
            "parent" => Some(Self::Parent),
            _ => None,
        }
    }
}

/// Persistent entity identity declaration (`identities`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransitionIdentity {
    /// Target record type name (`type` on wire).
    pub entity_type: String,
    /// Key field name(s) forming the local entity identity.
    pub key: Vec<String>,
    /// Uniqueness scope (`universe` or `parent`).
    pub scope: IdentityScope,
    /// Optional separator used for parent-scoped keys (defaults to `"/"`).
    pub separator: Option<String>,
}

/// Ordering constraint direction for [`TransitionEntityInvariant::Monotonic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MonotonicDirection {
    /// `after >= before` (reflexive).
    NonDecreasing,
    /// `after > before` (irreflexive).
    StrictlyIncreasing,
    /// `after <= before` (reflexive).
    NonIncreasing,
    /// `after < before` (irreflexive).
    StrictlyDecreasing,
}

impl MonotonicDirection {
    /// Wire string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NonDecreasing => "non_decreasing",
            Self::StrictlyIncreasing => "strictly_increasing",
            Self::NonIncreasing => "non_increasing",
            Self::StrictlyDecreasing => "strictly_decreasing",
        }
    }

    /// Parse a wire direction string.
    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "non_decreasing" => Some(Self::NonDecreasing),
            "strictly_increasing" => Some(Self::StrictlyIncreasing),
            "non_increasing" => Some(Self::NonIncreasing),
            "strictly_decreasing" => Some(Self::StrictlyDecreasing),
            _ => None,
        }
    }

    /// Whether the relation is reflexive (`non_decreasing` or `non_increasing`).
    pub fn is_reflexive(self) -> bool {
        matches!(self, Self::NonDecreasing | Self::NonIncreasing)
    }

    fn ir_op(self) -> &'static str {
        match self {
            Self::NonDecreasing => ">=",
            Self::StrictlyIncreasing => ">",
            Self::NonIncreasing => "<=",
            Self::StrictlyDecreasing => "<",
        }
    }
}

/// Declarative per-entity transition invariant (`entity_invariants`).
#[derive(Debug, Clone, PartialEq)]
pub enum TransitionEntityInvariant {
    /// Specified fields may not change on matched entity instances.
    Immutable {
        /// Invariant identifier.
        name: String,
        /// Entity type name (`type` on wire).
        entity_type: String,
        /// Non-empty list of immutable field names.
        fields: Vec<String>,
        /// Optional severity override.
        severity: Option<IrSeverity>,
        /// Optional custom diagnostic tail.
        tail: Option<IrElseTail>,
    },
    /// Numeric or quantity field obeys a monotonic ordering across matched instances.
    Monotonic {
        /// Invariant identifier.
        name: String,
        /// Entity type name (`type` on wire).
        entity_type: String,
        /// Target field name.
        field: String,
        /// Required monotonic direction.
        direction: MonotonicDirection,
        /// Optional severity override.
        severity: Option<IrSeverity>,
        /// Optional custom diagnostic tail.
        tail: Option<IrElseTail>,
    },
    /// General predicate evaluated on matched entity pairs.
    OnMatched {
        /// Invariant identifier.
        name: String,
        /// Entity type name (`type` on wire).
        entity_type: String,
        /// Boolean condition IR expression.
        cond: IrExpr,
        /// Optional severity override.
        severity: Option<IrSeverity>,
        /// Optional custom diagnostic tail.
        tail: Option<IrElseTail>,
    },
    /// Predicate evaluated on newly added entity instances.
    OnAdded {
        /// Invariant identifier.
        name: String,
        /// Entity type name (`type` on wire).
        entity_type: String,
        /// Boolean condition IR expression.
        cond: IrExpr,
        /// Optional severity override.
        severity: Option<IrSeverity>,
        /// Optional custom diagnostic tail.
        tail: Option<IrElseTail>,
    },
    /// Predicate evaluated on removed entity instances.
    OnRemoved {
        /// Invariant identifier.
        name: String,
        /// Entity type name (`type` on wire).
        entity_type: String,
        /// Boolean condition IR expression.
        cond: IrExpr,
        /// Optional severity override.
        severity: Option<IrSeverity>,
        /// Optional custom diagnostic tail.
        tail: Option<IrElseTail>,
    },
}

impl TransitionEntityInvariant {
    /// Kind tag string on the wire (`"immutable"`, `"monotonic"`, `"on_matched"`, `"on_added"`, `"on_removed"`).
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Immutable { .. } => "immutable",
            Self::Monotonic { .. } => "monotonic",
            Self::OnMatched { .. } => "on_matched",
            Self::OnAdded { .. } => "on_added",
            Self::OnRemoved { .. } => "on_removed",
        }
    }

    /// Invariant name.
    pub fn name(&self) -> &str {
        match self {
            Self::Immutable { name, .. }
            | Self::Monotonic { name, .. }
            | Self::OnMatched { name, .. }
            | Self::OnAdded { name, .. }
            | Self::OnRemoved { name, .. } => name,
        }
    }

    /// Target entity type name.
    pub fn entity_type(&self) -> &str {
        match self {
            Self::Immutable { entity_type, .. }
            | Self::Monotonic { entity_type, .. }
            | Self::OnMatched { entity_type, .. }
            | Self::OnAdded { entity_type, .. }
            | Self::OnRemoved { entity_type, .. } => entity_type,
        }
    }

    fn severity(&self) -> Option<IrSeverity> {
        match self {
            Self::Immutable { severity, .. }
            | Self::Monotonic { severity, .. }
            | Self::OnMatched { severity, .. }
            | Self::OnAdded { severity, .. }
            | Self::OnRemoved { severity, .. } => *severity,
        }
    }

    fn tail(&self) -> Option<&IrElseTail> {
        match self {
            Self::Immutable { tail, .. }
            | Self::Monotonic { tail, .. }
            | Self::OnMatched { tail, .. }
            | Self::OnAdded { tail, .. }
            | Self::OnRemoved { tail, .. } => tail.as_ref(),
        }
    }
}

/// Default frame policy for unmentioned entities in a transition (`frame.default`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameDefaultPolicy {
    /// Reject additions, removals, and unmentioned modifications.
    PreserveUnmentioned,
    /// Allow changes unless explicitly forbidden.
    AllowAll,
}

impl FrameDefaultPolicy {
    /// Wire string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreserveUnmentioned => "preserve_unmentioned",
            Self::AllowAll => "allow_all",
        }
    }

    /// Parse a wire policy string.
    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "preserve_unmentioned" => Some(Self::PreserveUnmentioned),
            "allow_all" => Some(Self::AllowAll),
            _ => None,
        }
    }
}

/// Per-entity mutability clause inside [`TransitionFrame`].
#[derive(Debug, Clone, PartialEq)]
pub struct MutableEntityFrame {
    /// Entity type name (`type` on wire).
    pub entity_type: String,
    /// Optional expression returning key string or string[] allowed to mutate (`keys_expr`).
    pub keys_expr: Option<IrExpr>,
    /// Optional allowed mutable field names; when `None`, all fields of matched entities may change.
    pub fields: Option<Vec<String>>,
}

/// Frame policy restricting state mutations allowed by a transition (`frame`).
#[derive(Debug, Clone, PartialEq)]
pub struct TransitionFrame {
    /// Default handling for entities/changes not explicitly listed (`default` on wire).
    pub default_policy: FrameDefaultPolicy,
    /// Permitted mutable entity clauses.
    pub mutable_entities: Option<Vec<MutableEntityFrame>>,
    /// Entity types permitted to be added even under `preserve_unmentioned`.
    pub allow_add: Option<Vec<String>>,
    /// Entity types explicitly forbidden from being added.
    pub forbid_add: Option<Vec<String>>,
    /// Entity types permitted to be removed even under `preserve_unmentioned`.
    pub allow_remove: Option<Vec<String>>,
    /// Entity types explicitly forbidden from being removed.
    pub forbid_remove: Option<Vec<String>>,
}

/// Kind of transition rule (`"function"` vs `"relation"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransitionKind {
    /// Deterministic functional transition specifying `compute`.
    Function,
    /// Non-deterministic relational transition governed by `frame` + `postconditions`.
    Relation,
}

impl TransitionKind {
    /// Wire string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Relation => "relation",
        }
    }

    /// Parse a wire transition kind string.
    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "function" => Some(Self::Function),
            "relation" => Some(Self::Relation),
            _ => None,
        }
    }
}

/// Single transition specification inside [`TransitionIrEnvelope`].
#[derive(Debug, Clone, PartialEq)]
pub struct TransitionRule {
    /// Unique transition identifier.
    pub name: String,
    /// Functional or relational kind.
    pub kind: TransitionKind,
    /// Optional discriminant event tag field name.
    pub tag_field: Option<String>,
    /// Optional discriminant event tag literal scalar value.
    pub tag_value: Option<IrScalar>,
    /// Optional narrowed event IR type for this transition.
    pub event_type: Option<IrType>,
    /// Precondition `assert` / `when` members evaluated on `(before, event, before_entities)`.
    pub preconditions: Vec<IrMember>,
    /// Next-state computation expression (`function` transitions only).
    pub compute: Option<IrExpr>,
    /// Optional frame policy restricting entity additions/removals/field updates.
    pub frame: Option<TransitionFrame>,
    /// Postcondition `assert` / `when` members evaluated on `(before, after, event, ...)`.
    pub postconditions: Vec<IrMember>,
}

/// Top-level portable `transition-ir/v1` contract envelope.
#[derive(Debug, Clone, PartialEq)]
pub struct TransitionIrEnvelope {
    /// Format version (`"1.0"`).
    pub transition_ir_version: String,
    /// Contract name.
    pub name: String,
    /// `decl-ir/v1` envelope defining state types, constraints, derived fields, and root input.
    pub state_model: IrEnvelope,
    /// Named record type inside `state_model` representing the state snapshot.
    pub state_type: String,
    /// Optional `decl-ir/v1` envelope defining event union/types.
    pub event_model: Option<IrEnvelope>,
    /// Persistent entity identity declarations.
    pub identities: Vec<TransitionIdentity>,
    /// Declarative entity invariants (`immutable`, `monotonic`, `on_*`).
    pub entity_invariants: Vec<TransitionEntityInvariant>,
    /// Global state invariants evaluated across `(before, after)`.
    pub state_invariants: Vec<IrMember>,
    /// Transition definitions keyed logically by unique `name`.
    pub transitions: Vec<TransitionRule>,
    /// Shared diagnostic declarations usable from rules and state/event models.
    pub diagnostics: Vec<IrDecl>,
    /// Extension identifiers declared on this contract envelope.
    pub extensions: Vec<String>,
}

/// Result returned by [`parse_transition_ir`].
#[derive(Debug, Clone)]
pub struct TransitionParseResult {
    /// `true` when parsing and wire validation succeeded with no error diagnostics.
    pub ok: bool,
    /// Canonical decoded envelope when `ok` is `true`.
    pub envelope: Option<TransitionIrEnvelope>,
    /// Ordered wire/parse issues.
    pub diagnostics: Vec<TransitionIssue>,
}

/// Options controlling transition IR parsing, validation, and compilation.
#[derive(Debug, Clone, Default)]
pub struct TransitionCompileOptions {
    /// Allowed extension identifiers beyond core `transition-ir/v1` / `decl-ir/v1`.
    pub allow_extensions: Vec<String>,
    /// JSON paths on state marked `Type::big_int` (used by host interop helpers).
    pub state_bigint_paths: HashSet<String>,
    /// JSON paths on event marked `Type::big_int`.
    pub event_bigint_paths: HashSet<String>,
    /// Whether to enforce JS-safe 53-bit integer checks (primarily relevant for cross-runtime parity).
    pub strict_js_safe_int: bool,
}

// ---------------- Wire Encoding Helpers (exact TS key order) ----------------

fn enc_template_part(p: &IrTemplatePart) -> String {
    match p {
        IrTemplatePart::Text(v) => format!("{{\"k\":\"text\",\"v\":{}}}", json_str(v)),
        IrTemplatePart::Expr(ex) => format!("{{\"k\":\"expr\",\"expr\":{}}}", ir_expr_to_json(ex)),
    }
}

fn enc_diag_decl(decl: &IrDecl) -> String {
    let IrDeclBody::Diagnostic {
        name,
        params,
        severity,
        template,
    } = &decl.body
    else {
        return ir_decl_to_json(decl);
    };
    let ps: Vec<String> = params
        .iter()
        .map(|p| {
            format!(
                "{{\"name\":{},\"type\":{}}}",
                json_str(&p.name),
                ir_type_to_json(&p.ty)
            )
        })
        .collect();
    let tpl: Vec<String> = template.iter().map(enc_template_part).collect();
    let exported_part = if decl.exported {
        ",\"exported\":true"
    } else {
        ""
    };
    format!(
        "{{\"d\":\"diagnostic\",\"name\":{},\"params\":[{}],\"severity\":{},\"template\":[{}]{exported_part}}}",
        json_str(name),
        ps.join(","),
        json_str(severity.as_str()),
        tpl.join(",")
    )
}

fn enc_identity(id: &TransitionIdentity) -> String {
    let keys: Vec<String> = id.key.iter().map(|k| json_str(k)).collect();
    let mut parts = vec![
        format!("\"type\":{}", json_str(&id.entity_type)),
        format!("\"key\":[{}]", keys.join(",")),
        format!("\"scope\":{}", json_str(id.scope.as_str())),
    ];
    if let Some(ref sep) = id.separator {
        parts.push(format!("\"separator\":{}", json_str(sep)));
    }
    format!("{{{}}}", parts.join(","))
}

fn enc_entity_invariant(inv: &TransitionEntityInvariant) -> String {
    let mut parts = vec![
        format!("\"kind\":{}", json_str(inv.kind_str())),
        format!("\"name\":{}", json_str(inv.name())),
        format!("\"type\":{}", json_str(inv.entity_type())),
    ];
    match inv {
        TransitionEntityInvariant::Immutable { fields, .. } => {
            let fs: Vec<String> = fields.iter().map(|f| json_str(f)).collect();
            parts.push(format!("\"fields\":[{}]", fs.join(",")));
        }
        TransitionEntityInvariant::Monotonic {
            field, direction, ..
        } => {
            parts.push(format!("\"field\":{}", json_str(field)));
            parts.push(format!("\"direction\":{}", json_str(direction.as_str())));
        }
        TransitionEntityInvariant::OnMatched { cond, .. }
        | TransitionEntityInvariant::OnAdded { cond, .. }
        | TransitionEntityInvariant::OnRemoved { cond, .. } => {
            parts.push(format!("\"cond\":{}", ir_expr_to_json(cond)));
        }
    }
    if let Some(sev) = inv.severity() {
        parts.push(format!("\"severity\":{}", json_str(sev.as_str())));
    }
    if let Some(tail) = inv.tail() {
        parts.push(format!("\"tail\":{}", ir_tail_to_json(tail)));
    }
    format!("{{{}}}", parts.join(","))
}

fn enc_mutable_entity_frame(m: &MutableEntityFrame) -> String {
    let mut parts = vec![format!("\"type\":{}", json_str(&m.entity_type))];
    if let Some(ref ke) = m.keys_expr {
        parts.push(format!("\"keys_expr\":{}", ir_expr_to_json(ke)));
    }
    if let Some(ref fs) = m.fields {
        let items: Vec<String> = fs.iter().map(|f| json_str(f)).collect();
        parts.push(format!("\"fields\":[{}]", items.join(",")));
    }
    format!("{{{}}}", parts.join(","))
}

fn enc_str_vec(xs: &[String]) -> String {
    let items: Vec<String> = xs.iter().map(|s| json_str(s)).collect();
    format!("[{}]", items.join(","))
}

fn enc_frame(f: &TransitionFrame) -> String {
    let mut parts = vec![format!(
        "\"default\":{}",
        json_str(f.default_policy.as_str())
    )];
    if let Some(ref muts) = f.mutable_entities {
        let ms: Vec<String> = muts.iter().map(enc_mutable_entity_frame).collect();
        parts.push(format!("\"mutable_entities\":[{}]", ms.join(",")));
    }
    if let Some(ref aa) = f.allow_add {
        parts.push(format!("\"allow_add\":{}", enc_str_vec(aa)));
    }
    if let Some(ref fa) = f.forbid_add {
        parts.push(format!("\"forbid_add\":{}", enc_str_vec(fa)));
    }
    if let Some(ref ar) = f.allow_remove {
        parts.push(format!("\"allow_remove\":{}", enc_str_vec(ar)));
    }
    if let Some(ref fr) = f.forbid_remove {
        parts.push(format!("\"forbid_remove\":{}", enc_str_vec(fr)));
    }
    format!("{{{}}}", parts.join(","))
}

fn enc_transition_rule(tr: &TransitionRule) -> String {
    let pre: Vec<String> = tr.preconditions.iter().map(ir_member_to_json).collect();
    let post: Vec<String> = tr.postconditions.iter().map(ir_member_to_json).collect();
    let mut parts = vec![
        format!("\"name\":{}", json_str(&tr.name)),
        format!("\"kind\":{}", json_str(tr.kind.as_str())),
    ];
    if let Some(ref tf) = tr.tag_field {
        parts.push(format!("\"tag_field\":{}", json_str(tf)));
    }
    if let Some(ref tv) = tr.tag_value {
        parts.push(format!("\"tag_value\":{}", enc_scalar(tv)));
    }
    if let Some(ref et) = tr.event_type {
        parts.push(format!("\"event_type\":{}", ir_type_to_json(et)));
    }
    parts.push(format!("\"preconditions\":[{}]", pre.join(",")));
    if let Some(ref comp) = tr.compute {
        parts.push(format!("\"compute\":{}", ir_expr_to_json(comp)));
    }
    if let Some(ref fr) = tr.frame {
        parts.push(format!("\"frame\":{}", enc_frame(fr)));
    }
    parts.push(format!("\"postconditions\":[{}]", post.join(",")));
    format!("{{{}}}", parts.join(","))
}

/// Serialize a [`TransitionIrEnvelope`] into canonical single-line `transition-ir/v1` JSON.
pub fn serialize_transition_ir(envelope: &TransitionIrEnvelope) -> Result<String, String> {
    let sm = serialize_ir(&envelope.state_model)?;
    let em = match &envelope.event_model {
        Some(ev) => Some(serialize_ir(ev)?),
        None => None,
    };
    let mut parts = vec![
        format!(
            "\"transition_ir_version\":{}",
            json_str(&envelope.transition_ir_version)
        ),
        format!("\"name\":{}", json_str(&envelope.name)),
        format!("\"state_model\":{sm}"),
        format!("\"state_type\":{}", json_str(&envelope.state_type)),
    ];
    if let Some(ref ev_json) = em {
        parts.push(format!("\"event_model\":{ev_json}"));
    }
    let ids: Vec<String> = envelope.identities.iter().map(enc_identity).collect();
    let einvs: Vec<String> = envelope
        .entity_invariants
        .iter()
        .map(enc_entity_invariant)
        .collect();
    let sinvs: Vec<String> = envelope
        .state_invariants
        .iter()
        .map(ir_member_to_json)
        .collect();
    let trs: Vec<String> = envelope
        .transitions
        .iter()
        .map(enc_transition_rule)
        .collect();
    let diags: Vec<String> = envelope.diagnostics.iter().map(enc_diag_decl).collect();
    parts.push(format!("\"identities\":[{}]", ids.join(",")));
    parts.push(format!("\"entity_invariants\":[{}]", einvs.join(",")));
    parts.push(format!("\"state_invariants\":[{}]", sinvs.join(",")));
    parts.push(format!("\"transitions\":[{}]", trs.join(",")));
    parts.push(format!("\"diagnostics\":[{}]", diags.join(",")));
    parts.push(format!(
        "\"extensions\":{}",
        enc_str_vec(&envelope.extensions)
    ));
    Ok(format!("{{{}}}", parts.join(",")))
}

// ---------------- Wire Decoding & Validation (`E1001`–`E1003`) ----------------

fn raw_value_to_json_preview(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        Value::Int(n) => n.to_big().to_string(),
        Value::Float(f) => js_num_str(*f),
        Value::Str(s) => json_str(s),
        Value::JArr(xs) => {
            let parts: Vec<String> = xs.iter().map(raw_value_to_json_preview).collect();
            format!("[{}]", parts.join(","))
        }
        Value::JObj(es) => {
            let parts: Vec<String> = es
                .iter()
                .map(|(k, vv)| format!("{}:{}", json_str(k), raw_value_to_json_preview(vv)))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        _ => "null".into(),
    }
}

fn push_ir_err(
    issues: &mut Vec<TransitionIssue>,
    code: &str,
    message: impl Into<String>,
    path: impl Into<String>,
) {
    let mut iss = make_issue(TransitionPhase::Ir, IrSeverity::Error, message, path, "$");
    iss.code = Some(code.to_string());
    issues.push(iss);
}

fn read_non_empty_str_array(
    val: Option<&Value>,
    path: &str,
    label: &str,
    issues: &mut Vec<TransitionIssue>,
) -> Option<Vec<String>> {
    let Some(Value::JArr(items)) = val else {
        push_ir_err(
            issues,
            "E1002",
            format!("{path} must be a non-empty string[]"),
            path,
        );
        return None;
    };
    if items.is_empty() {
        push_ir_err(
            issues,
            "E1002",
            format!("{path} must be a non-empty {label}"),
            path,
        );
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items.iter() {
        let Some(s) = as_non_empty_str(item) else {
            push_ir_err(
                issues,
                "E1002",
                format!("{path} must be a non-empty {label}"),
                path,
            );
            return None;
        };
        out.push(s.to_string());
    }
    Some(out)
}

fn read_optional_str_array(
    val: Option<&Value>,
    path: &str,
    issues: &mut Vec<TransitionIssue>,
) -> Option<Vec<String>> {
    let v = val?;
    let Value::JArr(items) = v else {
        push_ir_err(
            issues,
            "E1002",
            format!("{path} must be an array of strings"),
            path,
        );
        return None;
    };
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let Value::Str(s) = item else {
            push_ir_err(
                issues,
                "E1002",
                format!("{path}[{idx}] must be a string"),
                format!("{path}[{idx}]"),
            );
            return None;
        };
        out.push(s.to_string());
    }
    Some(out)
}

fn decode_nested_ir_model(
    raw: Option<&Value>,
    field_path: &str,
    allowed_ext: &HashSet<&str>,
    issues: &mut Vec<TransitionIssue>,
) -> Option<IrEnvelope> {
    let Some(v) = raw else {
        push_ir_err(
            issues,
            "E1002",
            format!("{field_path} must be an IrEnvelope"),
            field_path,
        );
        return None;
    };
    let Some(entries) = field_map(v) else {
        push_ir_err(
            issues,
            "E1002",
            format!("{field_path} must be an IrEnvelope"),
            field_path,
        );
        return None;
    };
    if let Some(Value::JArr(exts)) = get_field(entries, "extensions") {
        for ext_val in exts.iter() {
            if let Value::Str(s) = ext_val {
                if !allowed_ext.contains(s.as_ref()) {
                    push_ir_err(
                        issues,
                        "E1003",
                        format!("{field_path}: unsupported IR extension '{s}'"),
                        field_path,
                    );
                }
            }
        }
    }
    let mut dec = IrDecoder::new(field_path);
    let env_opt = dec.read_envelope(v);
    for d in dec.diags {
        if d.code.as_deref() == Some("E1003") {
            // Check allowed_ext before forwarding E1003
            let mut stripped_by_allowed = false;
            for allowed in allowed_ext {
                if d.message.contains(&format!("'{allowed}'")) {
                    stripped_by_allowed = true;
                    break;
                }
            }
            if stripped_by_allowed {
                continue;
            }
        }
        let code = match d.code.as_deref() {
            Some("E1003") => "E1003",
            Some("E1001") => "E1001",
            _ => "E1002",
        };
        push_ir_err(
            issues,
            code,
            format!("{field_path}: {}", d.message),
            field_path,
        );
    }
    if let Some(mut env) = env_opt {
        if !allowed_ext.is_empty() {
            env.extensions.retain(|e| !allowed_ext.contains(e.as_str()));
        }
        let extra = validate_ir_envelope(&env, field_path);
        for d in extra {
            let code = match d.code.as_deref() {
                Some("E1003") => "E1003",
                Some("E1001") => "E1001",
                _ => "E1002",
            };
            push_ir_err(
                issues,
                code,
                format!("{field_path}: {}", d.message),
                field_path,
            );
        }
        Some(env)
    } else {
        None
    }
}

fn decode_and_validate_transition_value(
    raw: &Value,
    allow_extensions: &[String],
) -> (Option<TransitionIrEnvelope>, Vec<TransitionIssue>) {
    let mut issues = Vec::new();
    let Some(top) = field_map(raw) else {
        push_ir_err(
            &mut issues,
            "E1001",
            "transition IR envelope must be a JSON object",
            "$",
        );
        return (None, sort_transition_issues(&issues));
    };

    let version_val = get_field(top, "transition_ir_version");
    match version_val {
        Some(Value::Str(s)) if s.as_ref() == TRANSITION_IR_VERSION => {}
        Some(v) => {
            push_ir_err(
                &mut issues,
                "E1001",
                format!(
                    "unsupported or missing transition_ir_version: {}",
                    raw_value_to_json_preview(v)
                ),
                "$.transition_ir_version",
            );
        }
        None => {
            push_ir_err(
                &mut issues,
                "E1001",
                "unsupported or missing transition_ir_version: undefined",
                "$.transition_ir_version",
            );
        }
    }

    let name = match get_field(top, "name").and_then(as_non_empty_str) {
        Some(s) => s.to_string(),
        None => {
            push_ir_err(
                &mut issues,
                "E1002",
                "envelope.name must be a non-empty string",
                "$.name",
            );
            String::new()
        }
    };

    let state_type = match get_field(top, "state_type").and_then(as_non_empty_str) {
        Some(s) => s.to_string(),
        None => {
            push_ir_err(
                &mut issues,
                "E1002",
                "envelope.state_type must be a non-empty string",
                "$.state_type",
            );
            String::new()
        }
    };

    let allowed_ext: HashSet<&str> = allow_extensions.iter().map(String::as_str).collect();
    let mut extensions = Vec::new();
    match get_field(top, "extensions") {
        Some(Value::JArr(items)) => {
            for (idx, item) in items.iter().enumerate() {
                if let Value::Str(s) = item {
                    let s_str = s.as_ref();
                    if !allowed_ext.contains(s_str) {
                        push_ir_err(
                            &mut issues,
                            "E1003",
                            format!("unsupported transition IR extension '{s_str}'"),
                            format!("$.extensions[{idx}]"),
                        );
                    }
                    extensions.push(s_str.to_string());
                } else {
                    push_ir_err(
                        &mut issues,
                        "E1002",
                        "extension entry must be a string",
                        format!("$.extensions[{idx}]"),
                    );
                }
            }
        }
        _ => {
            push_ir_err(
                &mut issues,
                "E1002",
                "extensions must be an array",
                "$.extensions",
            );
        }
    }

    let state_model = decode_nested_ir_model(
        get_field(top, "state_model"),
        "$.state_model",
        &allowed_ext,
        &mut issues,
    );
    let event_model = match get_field(top, "event_model") {
        Some(v) => decode_nested_ir_model(Some(v), "$.event_model", &allowed_ext, &mut issues),
        None => None,
    };

    let mut dec = IrDecoder::new("<transition>");

    let mut diagnostics = Vec::new();
    match get_field(top, "diagnostics") {
        Some(Value::JArr(items)) => {
            for (idx, item) in items.iter().enumerate() {
                if let Some(d) = dec.read_decl(item, &format!("$.diagnostics[{idx}]")) {
                    diagnostics.push(d);
                }
            }
        }
        _ => {
            push_ir_err(
                &mut issues,
                "E1002",
                "diagnostics must be an array",
                "$.diagnostics",
            );
        }
    }

    let mut identities = Vec::new();
    match get_field(top, "identities") {
        Some(Value::JArr(items)) => {
            for (idx, item) in items.iter().enumerate() {
                let p = format!("$.identities[{idx}]");
                let Some(id_map) = field_map(item) else {
                    push_ir_err(&mut issues, "E1002", format!("{p} must be an object"), &p);
                    continue;
                };
                let et = match get_field(id_map, "type").and_then(as_non_empty_str) {
                    Some(s) => s.to_string(),
                    None => {
                        push_ir_err(
                            &mut issues,
                            "E1002",
                            format!("{p}.type must be a non-empty string"),
                            format!("{p}.type"),
                        );
                        String::new()
                    }
                };
                let key = read_non_empty_str_array(
                    get_field(id_map, "key"),
                    &format!("{p}.key"),
                    "string[]",
                    &mut issues,
                )
                .unwrap_or_default();
                let scope = match get_field(id_map, "scope").and_then(|v| match v {
                    Value::Str(s) => IdentityScope::parse_str(s),
                    _ => None,
                }) {
                    Some(sc) => sc,
                    None => {
                        push_ir_err(
                            &mut issues,
                            "E1002",
                            format!("{p}.scope must be 'universe' or 'parent'"),
                            format!("{p}.scope"),
                        );
                        IdentityScope::Universe
                    }
                };
                let separator = match get_field(id_map, "separator") {
                    None => None,
                    Some(Value::Str(s)) => Some(s.to_string()),
                    Some(_) => {
                        push_ir_err(
                            &mut issues,
                            "E1002",
                            format!("{p}.separator must be a string"),
                            format!("{p}.separator"),
                        );
                        None
                    }
                };
                if !et.is_empty() && !key.is_empty() {
                    identities.push(TransitionIdentity {
                        entity_type: et,
                        key,
                        scope,
                        separator,
                    });
                }
            }
        }
        _ => {
            push_ir_err(
                &mut issues,
                "E1002",
                "identities must be an array",
                "$.identities",
            );
        }
    }

    let mut entity_invariants = Vec::new();
    match get_field(top, "entity_invariants") {
        Some(Value::JArr(items)) => {
            for (idx, item) in items.iter().enumerate() {
                let p = format!("$.entity_invariants[{idx}]");
                let Some(ei_map) = field_map(item) else {
                    push_ir_err(&mut issues, "E1002", format!("{p} must be an object"), &p);
                    continue;
                };
                let inv_name = match get_field(ei_map, "name").and_then(as_non_empty_str) {
                    Some(s) => s.to_string(),
                    None => {
                        push_ir_err(
                            &mut issues,
                            "E1002",
                            format!("{p}.name must be a non-empty string"),
                            format!("{p}.name"),
                        );
                        String::new()
                    }
                };
                let inv_type = match get_field(ei_map, "type").and_then(as_non_empty_str) {
                    Some(s) => s.to_string(),
                    None => {
                        push_ir_err(
                            &mut issues,
                            "E1002",
                            format!("{p}.type must be a non-empty string"),
                            format!("{p}.type"),
                        );
                        String::new()
                    }
                };
                let severity = match get_field(ei_map, "severity") {
                    None => None,
                    Some(Value::Str(s)) => match s.as_ref() {
                        "error" => Some(IrSeverity::Error),
                        "warn" => Some(IrSeverity::Warn),
                        "info" => Some(IrSeverity::Info),
                        _ => {
                            push_ir_err(
                                &mut issues,
                                "E1002",
                                format!("{p}.severity must be error | warn | info"),
                                format!("{p}.severity"),
                            );
                            None
                        }
                    },
                    Some(_) => {
                        push_ir_err(
                            &mut issues,
                            "E1002",
                            format!("{p}.severity must be error | warn | info"),
                            format!("{p}.severity"),
                        );
                        None
                    }
                };
                let tail = get_field(ei_map, "tail")
                    .and_then(|tv| dec.read_tail(tv, &format!("{p}.tail")));
                let kind_str = get_field(ei_map, "kind")
                    .and_then(as_non_empty_str)
                    .unwrap_or("");
                match kind_str {
                    "immutable" => {
                        if let Some(fields) = read_non_empty_str_array(
                            get_field(ei_map, "fields"),
                            &format!("{p}.fields"),
                            "string[]",
                            &mut issues,
                        ) {
                            entity_invariants.push(TransitionEntityInvariant::Immutable {
                                name: inv_name,
                                entity_type: inv_type,
                                fields,
                                severity,
                                tail,
                            });
                        }
                    }
                    "monotonic" => {
                        let field = match get_field(ei_map, "field").and_then(as_non_empty_str) {
                            Some(s) => Some(s.to_string()),
                            None => {
                                push_ir_err(
                                    &mut issues,
                                    "E1002",
                                    format!("{p}.field must be a non-empty string"),
                                    format!("{p}.field"),
                                );
                                None
                            }
                        };
                        let dir = match get_field(ei_map, "direction").and_then(|v| match v {
                            Value::Str(s) => MonotonicDirection::parse_str(s),
                            _ => None,
                        }) {
                            Some(d) => Some(d),
                            None => {
                                push_ir_err(
                                    &mut issues,
                                    "E1002",
                                    format!("{p}.direction must be non_decreasing | strictly_increasing | non_increasing | strictly_decreasing"),
                                    format!("{p}.direction"),
                                );
                                None
                            }
                        };
                        if let (Some(f), Some(d)) = (field, dir) {
                            entity_invariants.push(TransitionEntityInvariant::Monotonic {
                                name: inv_name,
                                entity_type: inv_type,
                                field: f,
                                direction: d,
                                severity,
                                tail,
                            });
                        }
                    }
                    "on_matched" | "on_added" | "on_removed" => {
                        let Some(cv_raw) = get_field(ei_map, "cond") else {
                            push_ir_err(
                                &mut issues,
                                "E1002",
                                format!("{p}.cond is required"),
                                format!("{p}.cond"),
                            );
                            continue;
                        };
                        if let Some(cond) = dec.read_expr(cv_raw, &format!("{p}.cond")) {
                            let inv = match kind_str {
                                "on_matched" => TransitionEntityInvariant::OnMatched {
                                    name: inv_name,
                                    entity_type: inv_type,
                                    cond,
                                    severity,
                                    tail,
                                },
                                "on_added" => TransitionEntityInvariant::OnAdded {
                                    name: inv_name,
                                    entity_type: inv_type,
                                    cond,
                                    severity,
                                    tail,
                                },
                                _ => TransitionEntityInvariant::OnRemoved {
                                    name: inv_name,
                                    entity_type: inv_type,
                                    cond,
                                    severity,
                                    tail,
                                },
                            };
                            entity_invariants.push(inv);
                        }
                    }
                    _ => {
                        push_ir_err(
                            &mut issues,
                            "E1002",
                            format!(
                                "{p}.kind must be immutable | monotonic | on_matched | on_added | on_removed"
                            ),
                            format!("{p}.kind"),
                        );
                    }
                }
            }
        }
        _ => {
            push_ir_err(
                &mut issues,
                "E1002",
                "entity_invariants must be an array",
                "$.entity_invariants",
            );
        }
    }

    let mut state_invariants = Vec::new();
    match get_field(top, "state_invariants") {
        Some(Value::JArr(items)) => {
            for (idx, item) in items.iter().enumerate() {
                if let Some(m) = dec.read_member(item, &format!("$.state_invariants[{idx}]")) {
                    state_invariants.push(m);
                }
            }
        }
        _ => {
            push_ir_err(
                &mut issues,
                "E1002",
                "state_invariants must be an array",
                "$.state_invariants",
            );
        }
    }

    let mut transitions = Vec::new();
    match get_field(top, "transitions") {
        Some(Value::JArr(items)) => {
            let mut seen_names = HashSet::new();
            for (idx, item) in items.iter().enumerate() {
                let p = format!("$.transitions[{idx}]");
                let Some(tr_map) = field_map(item) else {
                    push_ir_err(&mut issues, "E1002", format!("{p} must be an object"), &p);
                    continue;
                };
                let tr_name = match get_field(tr_map, "name").and_then(as_non_empty_str) {
                    Some(s) => {
                        if !seen_names.insert(s.to_string()) {
                            push_ir_err(
                                &mut issues,
                                "E1002",
                                format!("duplicate transition name '{s}'"),
                                format!("{p}.name"),
                            );
                        }
                        s.to_string()
                    }
                    None => {
                        push_ir_err(
                            &mut issues,
                            "E1002",
                            format!("{p}.name must be a non-empty string"),
                            format!("{p}.name"),
                        );
                        String::new()
                    }
                };
                let tr_kind_raw = get_field(tr_map, "kind")
                    .and_then(as_non_empty_str)
                    .unwrap_or("");
                let kind = TransitionKind::parse_str(tr_kind_raw);
                let raw_compute = get_field(tr_map, "compute");
                let mut compute = None;
                match kind {
                    Some(TransitionKind::Function) => {
                        if let Some(cv_raw) = raw_compute {
                            compute = dec.read_expr(cv_raw, &format!("{p}.compute"));
                        } else {
                            push_ir_err(
                                &mut issues,
                                "E1002",
                                format!("functional transition '{tr_name}' requires compute"),
                                format!("{p}.compute"),
                            );
                        }
                    }
                    Some(TransitionKind::Relation) => {
                        if raw_compute.is_some() {
                            push_ir_err(
                                &mut issues,
                                "E1002",
                                format!(
                                    "relational transition '{tr_name}' must not define compute"
                                ),
                                format!("{p}.compute"),
                            );
                        }
                    }
                    None => {
                        push_ir_err(
                            &mut issues,
                            "E1002",
                            format!("{p}.kind must be 'function' or 'relation'"),
                            format!("{p}.kind"),
                        );
                    }
                }

                let tag_field = match get_field(tr_map, "tag_field") {
                    None => None,
                    Some(Value::Str(s)) => Some(s.to_string()),
                    Some(_) => {
                        push_ir_err(
                            &mut issues,
                            "E1002",
                            format!("{p}.tag_field must be a string"),
                            format!("{p}.tag_field"),
                        );
                        None
                    }
                };
                let tag_value = get_field(tr_map, "tag_value")
                    .and_then(|tv| dec.read_scalar(tv, &format!("{p}.tag_value")));
                let event_type = get_field(tr_map, "event_type")
                    .and_then(|et| dec.read_type(et, &format!("{p}.event_type")));

                let mut preconditions = Vec::new();
                match get_field(tr_map, "preconditions") {
                    Some(Value::JArr(mems)) => {
                        for (mi, mv) in mems.iter().enumerate() {
                            if let Some(m) =
                                dec.read_member(mv, &format!("{p}.preconditions[{mi}]"))
                            {
                                preconditions.push(m);
                            }
                        }
                    }
                    _ => {
                        push_ir_err(
                            &mut issues,
                            "E1002",
                            format!("{p}.preconditions must be an array"),
                            format!("{p}.preconditions"),
                        );
                    }
                }

                let frame = if let Some(fv) = get_field(tr_map, "frame") {
                    let fp = format!("{p}.frame");
                    if let Some(fm) = field_map(fv) {
                        let def_pol = match get_field(fm, "default").and_then(|v| match v {
                            Value::Str(s) => FrameDefaultPolicy::parse_str(s),
                            _ => None,
                        }) {
                            Some(pol) => pol,
                            None => {
                                push_ir_err(
                                    &mut issues,
                                    "E1002",
                                    format!("{fp}.default must be 'preserve_unmentioned' or 'allow_all'"),
                                    format!("{fp}.default"),
                                );
                                FrameDefaultPolicy::PreserveUnmentioned
                            }
                        };
                        let mutable_entities = match get_field(fm, "mutable_entities") {
                            None => None,
                            Some(Value::JArr(me_list)) => {
                                let mut out = Vec::with_capacity(me_list.len());
                                for (mei, mev) in me_list.iter().enumerate() {
                                    let mep = format!("{fp}.mutable_entities[{mei}]");
                                    let Some(mem_map) = field_map(mev) else {
                                        push_ir_err(
                                            &mut issues,
                                            "E1002",
                                            format!("{mep} must be an object"),
                                            &mep,
                                        );
                                        continue;
                                    };
                                    let et = match get_field(mem_map, "type")
                                        .and_then(as_non_empty_str)
                                    {
                                        Some(s) => s.to_string(),
                                        None => {
                                            push_ir_err(
                                                &mut issues,
                                                "E1002",
                                                format!("{mep}.type must be a non-empty string"),
                                                format!("{mep}.type"),
                                            );
                                            String::new()
                                        }
                                    };
                                    let keys_expr =
                                        get_field(mem_map, "keys_expr").and_then(|ke| {
                                            dec.read_expr(ke, &format!("{mep}.keys_expr"))
                                        });
                                    let fields = read_optional_str_array(
                                        get_field(mem_map, "fields"),
                                        &format!("{mep}.fields"),
                                        &mut issues,
                                    );
                                    out.push(MutableEntityFrame {
                                        entity_type: et,
                                        keys_expr,
                                        fields,
                                    });
                                }
                                Some(out)
                            }
                            Some(_) => {
                                push_ir_err(
                                    &mut issues,
                                    "E1002",
                                    format!("{fp}.mutable_entities must be an array"),
                                    format!("{fp}.mutable_entities"),
                                );
                                None
                            }
                        };
                        Some(TransitionFrame {
                            default_policy: def_pol,
                            mutable_entities,
                            allow_add: read_optional_str_array(
                                get_field(fm, "allow_add"),
                                &format!("{fp}.allow_add"),
                                &mut issues,
                            ),
                            forbid_add: read_optional_str_array(
                                get_field(fm, "forbid_add"),
                                &format!("{fp}.forbid_add"),
                                &mut issues,
                            ),
                            allow_remove: read_optional_str_array(
                                get_field(fm, "allow_remove"),
                                &format!("{fp}.allow_remove"),
                                &mut issues,
                            ),
                            forbid_remove: read_optional_str_array(
                                get_field(fm, "forbid_remove"),
                                &format!("{fp}.forbid_remove"),
                                &mut issues,
                            ),
                        })
                    } else {
                        push_ir_err(&mut issues, "E1002", format!("{fp} must be an object"), &fp);
                        None
                    }
                } else {
                    None
                };

                let mut postconditions = Vec::new();
                match get_field(tr_map, "postconditions") {
                    Some(Value::JArr(mems)) => {
                        for (mi, mv) in mems.iter().enumerate() {
                            if let Some(m) =
                                dec.read_member(mv, &format!("{p}.postconditions[{mi}]"))
                            {
                                postconditions.push(m);
                            }
                        }
                    }
                    _ => {
                        push_ir_err(
                            &mut issues,
                            "E1002",
                            format!("{p}.postconditions must be an array"),
                            format!("{p}.postconditions"),
                        );
                    }
                }

                if let Some(k) = kind {
                    if !tr_name.is_empty() {
                        transitions.push(TransitionRule {
                            name: tr_name,
                            kind: k,
                            tag_field,
                            tag_value,
                            event_type,
                            preconditions,
                            compute,
                            frame,
                            postconditions,
                        });
                    }
                }
            }
        }
        _ => {
            push_ir_err(
                &mut issues,
                "E1002",
                "transitions must be an array",
                "$.transitions",
            );
        }
    }

    for d in dec.diags {
        push_ir_err(
            &mut issues,
            d.code.as_deref().unwrap_or("E1002"),
            d.message,
            d.path,
        );
    }

    let sorted = sort_transition_issues(&issues);
    if has_error_issues(&sorted) || state_model.is_none() {
        return (None, sorted);
    }
    let env = TransitionIrEnvelope {
        transition_ir_version: TRANSITION_IR_VERSION.into(),
        name,
        state_model: state_model.expect("checked"),
        state_type,
        event_model,
        identities,
        entity_invariants,
        state_invariants,
        transitions,
        diagnostics,
        extensions,
    };
    (Some(env), sorted)
}

/// Parse and validate `transition-ir/v1` JSON losslessly without loading any parser or grammar.
pub fn parse_transition_ir(
    json_text: &str,
    options: Option<&TransitionCompileOptions>,
) -> TransitionParseResult {
    let raw = match validate_json_rfc8259(json_text)
        .and_then(|()| read_json(json_text).map_err(|_| String::new()))
    {
        Ok(v) => v,
        Err(_) => {
            let mut iss = make_issue(
                TransitionPhase::Ir,
                IrSeverity::Error,
                "invalid transition IR JSON",
                "$",
                "$",
            );
            iss.code = Some("E1001".into());
            return TransitionParseResult {
                ok: false,
                envelope: None,
                diagnostics: vec![iss],
            };
        }
    };
    let allow_ext = options
        .map(|o| o.allow_extensions.as_slice())
        .unwrap_or(&[]);
    let (env_opt, diagnostics) = decode_and_validate_transition_value(&raw, allow_ext);
    if env_opt.is_none() || has_error_issues(&diagnostics) {
        return TransitionParseResult {
            ok: false,
            envelope: None,
            diagnostics,
        };
    }
    let env = env_opt.expect("checked");
    TransitionParseResult {
        ok: true,
        envelope: Some(env),
        diagnostics,
    }
}

/// Validate an in-memory [`TransitionIrEnvelope`], returning deterministic wire issues.
pub fn validate_transition_ir(
    envelope: &TransitionIrEnvelope,
    options: Option<&TransitionCompileOptions>,
) -> Vec<TransitionIssue> {
    let allow_ext = options
        .map(|o| o.allow_extensions.as_slice())
        .unwrap_or(&[]);
    let json = match serialize_transition_ir(envelope) {
        Ok(j) => j,
        Err(err) => {
            let mut iss = make_issue(TransitionPhase::Ir, IrSeverity::Error, err, "$", "$");
            iss.code = Some("E1002".into());
            return vec![iss];
        }
    };
    let raw = match read_json(&json) {
        Ok(v) => v,
        Err(_) => {
            let mut iss = make_issue(
                TransitionPhase::Ir,
                IrSeverity::Error,
                "invalid transition IR JSON",
                "$",
                "$",
            );
            iss.code = Some("E1001".into());
            return vec![iss];
        }
    };
    decode_and_validate_transition_value(&raw, allow_ext).1
}

// ---------------- IrType Inspection & Coercion ----------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum MemberFieldKind {
    Required,
    Optional,
    Defaulted,
    Derived,
    Hidden,
}

#[derive(Clone)]
struct RecordFieldMeta {
    kind: MemberFieldKind,
    ty: Option<IrType>,
}

fn resolve_base_ir_type<'a>(
    mut ty: &'a IrType,
    types: &'a IndexMap<String, IrType>,
) -> Option<&'a IrType> {
    let mut seen = HashSet::new();
    loop {
        match ty {
            IrType::Named { name, .. } => {
                if matches!(
                    name.as_str(),
                    "ref" | "quantity" | "string" | "int" | "uint" | "float" | "bool" | "null"
                ) {
                    return Some(ty);
                }
                if !seen.insert(name.as_str()) {
                    return Some(ty);
                }
                let Some(next) = types.get(name) else {
                    return Some(ty);
                };
                ty = next;
            }
            _ => return Some(ty),
        }
    }
}

fn collect_record_members_from_ir_type(
    ty: &IrType,
    types: &IndexMap<String, IrType>,
) -> (bool, IndexMap<String, RecordFieldMeta>, bool) {
    let mut seen = HashSet::new();
    collect_record_members_rec(ty, types, &mut seen)
}

fn collect_record_members_rec(
    ty: &IrType,
    types: &IndexMap<String, IrType>,
    seen: &mut HashSet<String>,
) -> (bool, IndexMap<String, RecordFieldMeta>, bool) {
    match ty {
        IrType::Record { members, open } => {
            let mut out = IndexMap::new();
            fn walk(mems: &[IrMember], out: &mut IndexMap<String, RecordFieldMeta>) {
                for m in mems {
                    match &m.body {
                        IrMemberBody::Required { name, ty } => {
                            out.insert(
                                name.clone(),
                                RecordFieldMeta {
                                    kind: MemberFieldKind::Required,
                                    ty: Some(ty.clone()),
                                },
                            );
                        }
                        IrMemberBody::Optional { name, ty } => {
                            out.insert(
                                name.clone(),
                                RecordFieldMeta {
                                    kind: MemberFieldKind::Optional,
                                    ty: Some(ty.clone()),
                                },
                            );
                        }
                        IrMemberBody::Defaulted { name, ty, .. } => {
                            out.insert(
                                name.clone(),
                                RecordFieldMeta {
                                    kind: MemberFieldKind::Defaulted,
                                    ty: Some(ty.clone()),
                                },
                            );
                        }
                        IrMemberBody::Derived { name, ty, .. } => {
                            out.insert(
                                name.clone(),
                                RecordFieldMeta {
                                    kind: MemberFieldKind::Derived,
                                    ty: ty.clone(),
                                },
                            );
                        }
                        IrMemberBody::Hidden { name, ty, .. } => {
                            out.insert(
                                name.clone(),
                                RecordFieldMeta {
                                    kind: MemberFieldKind::Hidden,
                                    ty: ty.clone(),
                                },
                            );
                        }
                        IrMemberBody::When { body, .. } => walk(body, out),
                        IrMemberBody::Context { .. } | IrMemberBody::Assert { .. } => {}
                    }
                }
            }
            walk(members, &mut out);
            (true, out, *open)
        }
        IrType::Isect(arms) => {
            let mut merged = IndexMap::new();
            let mut any_rec = false;
            let mut all_open = !arms.is_empty();
            for a in arms {
                let (f, ms, o) = collect_record_members_rec(a, types, seen);
                if f {
                    any_rec = true;
                    merged.extend(ms);
                    all_open = all_open && o;
                }
            }
            (any_rec, merged, all_open)
        }
        IrType::Named { name, ext, .. } => {
            if matches!(name.as_str(), "ref" | "quantity") || !seen.insert(name.clone()) {
                return (false, IndexMap::new(), false);
            }
            let mut out = if let Some(target) = types.get(name) {
                collect_record_members_rec(target, types, seen)
            } else {
                (false, IndexMap::new(), false)
            };
            if let Some(ext_ty) = ext {
                let (f, ms, o) = collect_record_members_rec(ext_ty, types, seen);
                if f {
                    out.0 = true;
                    out.1.extend(ms);
                    out.2 = out.2 || o;
                }
            }
            out
        }
        _ => (false, IndexMap::new(), false),
    }
}

fn is_null_ir(ty: &IrType, types: &IndexMap<String, IrType>, seen: &mut HashSet<String>) -> bool {
    match ty {
        IrType::Prim(p) => p == "null",
        IrType::Lit(IrScalar::Null) => true,
        IrType::Named { name, .. } => {
            if name == "null" {
                return true;
            }
            if !seen.insert(name.clone()) {
                return false;
            }
            types.get(name).is_some_and(|t| is_null_ir(t, types, seen))
        }
        _ => false,
    }
}

fn is_int_like_ir(
    ty: &IrType,
    types: &IndexMap<String, IrType>,
    seen: &mut HashSet<String>,
) -> bool {
    match ty {
        IrType::Prim(p) => p == "int" || p == "uint",
        IrType::Lit(IrScalar::Int(_)) => true,
        IrType::Range { lo, hi, .. } => {
            matches!(lo, IrBound::Int(_)) || matches!(hi, IrBound::Int(_))
        }
        IrType::Named { name, .. } => {
            if name == "int" || name == "uint" {
                return true;
            }
            if !seen.insert(name.clone()) {
                return false;
            }
            types
                .get(name)
                .is_some_and(|t| is_int_like_ir(t, types, seen))
        }
        IrType::Union(arms) => {
            !arms.is_empty() && arms.iter().all(|a| is_int_like_ir(a, types, seen))
        }
        _ => false,
    }
}

fn is_float_like_ir(
    ty: &IrType,
    types: &IndexMap<String, IrType>,
    seen: &mut HashSet<String>,
) -> bool {
    match ty {
        IrType::Prim(p) => p == "float",
        IrType::Lit(IrScalar::Float(_)) => true,
        IrType::Range { lo, hi, .. } => {
            matches!(lo, IrBound::Float(_)) || matches!(hi, IrBound::Float(_))
        }
        IrType::Named { name, .. } => {
            if name == "float" {
                return true;
            }
            if !seen.insert(name.clone()) {
                return false;
            }
            types
                .get(name)
                .is_some_and(|t| is_float_like_ir(t, types, seen))
        }
        IrType::Union(arms) => {
            !arms.is_empty() && arms.iter().all(|a| is_float_like_ir(a, types, seen))
        }
        _ => false,
    }
}

fn is_string_like_ir(
    ty: &IrType,
    types: &IndexMap<String, IrType>,
    seen: &mut HashSet<String>,
) -> bool {
    match ty {
        IrType::Prim(p) => p == "string",
        IrType::Lit(IrScalar::Str(_)) | IrType::Pattern(_) => true,
        IrType::Named { name, .. } => {
            if name == "string" {
                return true;
            }
            if name == "ref" || name == "quantity" || !seen.insert(name.clone()) {
                return false;
            }
            types
                .get(name)
                .is_some_and(|t| is_string_like_ir(t, types, seen))
        }
        IrType::Union(arms) => {
            !arms.is_empty() && arms.iter().all(|a| is_string_like_ir(a, types, seen))
        }
        _ => false,
    }
}

fn is_prim_ir(
    ty: &IrType,
    prim_name: &str,
    types: &IndexMap<String, IrType>,
    seen: &mut HashSet<String>,
) -> bool {
    match ty {
        IrType::Prim(p) => p == prim_name,
        IrType::Lit(IrScalar::Bool(_)) if prim_name == "bool" => true,
        IrType::Named { name, .. } => {
            if name == prim_name {
                return true;
            }
            if !seen.insert(name.clone()) {
                return false;
            }
            types
                .get(name)
                .is_some_and(|t| is_prim_ir(t, prim_name, types, seen))
        }
        _ => false,
    }
}

fn is_array_ir(ty: &IrType, types: &IndexMap<String, IrType>, seen: &mut HashSet<String>) -> bool {
    match ty {
        IrType::Array { .. } => true,
        IrType::Named { name, .. } => {
            if !seen.insert(name.clone()) {
                return false;
            }
            types.get(name).is_some_and(|t| is_array_ir(t, types, seen))
        }
        _ => false,
    }
}

fn scalar_matches_core_value(s: &IrScalar, v: &CoreValue) -> bool {
    match (s, v) {
        (IrScalar::Null, CoreValue::Null) => true,
        (IrScalar::Bool(b1), CoreValue::Bool(b2)) => b1 == b2,
        (IrScalar::Str(s1), CoreValue::Str(s2)) => s1 == s2,
        (IrScalar::Int(i1), CoreValue::Int(i2)) => i1 == &i2.to_string(),
        (IrScalar::Float(f1), CoreValue::Float(f2)) => {
            f1.parse::<f64>().ok().is_some_and(|x| x == *f2)
        }
        _ => false,
    }
}

fn matches_record_or_map_arm(
    val: &CoreValue,
    arm: &IrType,
    types: &IndexMap<String, IrType>,
) -> bool {
    let CoreValue::Object(entries) = val else {
        return false;
    };
    let Some(base) = resolve_base_ir_type(arm, types) else {
        return false;
    };
    if matches!(base, IrType::Map { .. }) {
        return true;
    }
    let (found, members, open) = collect_record_members_from_ir_type(arm, types);
    if !found {
        return false;
    }
    let map: HashMap<&str, &CoreValue> = entries.iter().map(|(k, v)| (k.as_str(), v)).collect();
    for (m_name, mem) in &members {
        if let Some(IrType::Lit(sc)) = &mem.ty {
            let Some(fv) = map.get(m_name.as_str()) else {
                return false;
            };
            if !scalar_matches_core_value(sc, fv) {
                return false;
            }
        }
        if mem.kind == MemberFieldKind::Required && !map.contains_key(m_name.as_str()) {
            return false;
        }
    }
    if !open {
        for (k, _) in entries {
            if !members.contains_key(k) {
                return false;
            }
        }
    }
    true
}

fn unwrap_union_for_value<'a>(
    val: &CoreValue,
    union_ty: &'a IrType,
    types: &'a IndexMap<String, IrType>,
) -> Option<&'a IrType> {
    let IrType::Union(arms) = union_ty else {
        return None;
    };
    match val {
        CoreValue::Null => arms
            .iter()
            .find(|a| is_null_ir(a, types, &mut HashSet::new())),
        CoreValue::Bool(_) => arms
            .iter()
            .find(|a| is_prim_ir(a, "bool", types, &mut HashSet::new())),
        CoreValue::Int(_) => arms
            .iter()
            .find(|a| is_int_like_ir(a, types, &mut HashSet::new()))
            .or_else(|| {
                arms.iter()
                    .find(|a| is_float_like_ir(a, types, &mut HashSet::new()))
            }),
        CoreValue::Float(_) => arms
            .iter()
            .find(|a| is_float_like_ir(a, types, &mut HashSet::new()))
            .or_else(|| {
                arms.iter()
                    .find(|a| is_int_like_ir(a, types, &mut HashSet::new()))
            }),
        CoreValue::Str(_) => arms
            .iter()
            .find(|a| is_string_like_ir(a, types, &mut HashSet::new())),
        CoreValue::Array(_) => arms
            .iter()
            .find(|a| is_array_ir(a, types, &mut HashSet::new())),
        CoreValue::Object(_) => arms
            .iter()
            .find(|a| matches_record_or_map_arm(val, a, types)),
    }
}

fn find_ref_target_type_name(
    ty: &IrType,
    types: &IndexMap<String, IrType>,
    seen: &mut HashSet<String>,
) -> Option<String> {
    if let IrType::Named { name, args, .. } = ty {
        if name == "ref" {
            if let Some(IrType::Named { name: t, .. }) = args.first() {
                return Some(t.clone());
            }
            return None;
        }
        if seen.insert(name.clone()) {
            if let Some(t) = types.get(name) {
                return find_ref_target_type_name(t, types, seen);
            }
        }
    }
    None
}

fn ir_type_has_ref(
    ty: &IrType,
    types: &IndexMap<String, IrType>,
    seen: &mut HashSet<String>,
) -> bool {
    match ty {
        IrType::Named {
            name, args, ext, ..
        } => {
            if name == "ref" {
                return true;
            }
            if !seen.insert(name.clone()) {
                return false;
            }
            if let Some(t) = types.get(name) {
                if ir_type_has_ref(t, types, seen) {
                    return true;
                }
            }
            args.iter().any(|a| ir_type_has_ref(a, types, seen))
                || ext
                    .as_ref()
                    .is_some_and(|e| ir_type_has_ref(e, types, seen))
        }
        IrType::Array { elem, .. } => ir_type_has_ref(elem, types, seen),
        IrType::Map { key, val } => {
            ir_type_has_ref(key, types, seen) || ir_type_has_ref(val, types, seen)
        }
        IrType::Union(arms) | IrType::Isect(arms) => {
            arms.iter().any(|a| ir_type_has_ref(a, types, seen))
        }
        IrType::Record { members, .. } => members.iter().any(|m| match &m.body {
            IrMemberBody::Required { ty, .. }
            | IrMemberBody::Optional { ty, .. }
            | IrMemberBody::Defaulted { ty, .. } => ir_type_has_ref(ty, types, seen),
            _ => false,
        }),
        _ => false,
    }
}

fn coerce_core_for_ir_type(
    val: CoreValue,
    ty: Option<&IrType>,
    types: &IndexMap<String, IrType>,
) -> CoreValue {
    let Some(t) = ty else {
        return val;
    };
    let resolved = resolve_base_ir_type(t, types).unwrap_or(t);
    match (val, resolved) {
        (CoreValue::Int(b), _) => {
            let wants_float = match resolved {
                IrType::Union(arms) => {
                    arms.iter()
                        .any(|a| is_float_like_ir(a, types, &mut HashSet::new()))
                        && !arms
                            .iter()
                            .any(|a| is_int_like_ir(a, types, &mut HashSet::new()))
                }
                _ => {
                    is_float_like_ir(resolved, types, &mut HashSet::new())
                        && !is_int_like_ir(resolved, types, &mut HashSet::new())
                }
            };
            if wants_float {
                if let Some(f) = bigint_to_exact_f64(&b) {
                    return CoreValue::Float(if f == 0.0 { 0.0 } else { f });
                }
            }
            CoreValue::Int(b)
        }
        (CoreValue::Float(f), _) => {
            let norm = if f == 0.0 { 0.0 } else { f };
            let wants_int = !is_float_like_ir(resolved, types, &mut HashSet::new())
                && is_int_like_ir(resolved, types, &mut HashSet::new());
            if wants_int && norm.is_finite() && norm.fract() == 0.0 {
                if let Some(i) = num_bigint::BigInt::from_f64_exact(norm) {
                    return CoreValue::Int(i);
                }
            }
            CoreValue::Float(norm)
        }
        (v @ CoreValue::Array(_), IrType::Array { elem, .. }) => {
            let CoreValue::Array(items) = v else {
                unreachable!()
            };
            CoreValue::Array(
                items
                    .into_iter()
                    .map(|it| coerce_core_for_ir_type(it, Some(elem), types))
                    .collect(),
            )
        }
        (v @ CoreValue::Object(_), IrType::Map { val: mval, .. }) => {
            let CoreValue::Object(entries) = v else {
                unreachable!()
            };
            CoreValue::Object(
                entries
                    .into_iter()
                    .map(|(k, vv)| (k, coerce_core_for_ir_type(vv, Some(mval), types)))
                    .collect(),
            )
        }
        (
            CoreValue::Object(entries),
            IrType::Record { .. } | IrType::Isect(_) | IrType::Named { .. },
        ) => {
            let (found, members, _) = collect_record_members_from_ir_type(t, types);
            if !found {
                return CoreValue::Object(entries);
            }
            CoreValue::Object(
                entries
                    .into_iter()
                    .map(|(k, vv)| {
                        let fty = members.get(&k).and_then(|m| m.ty.as_ref());
                        (k, coerce_core_for_ir_type(vv, fty, types))
                    })
                    .collect(),
            )
        }
        (v, u @ IrType::Union(_)) => {
            if let Some(arm) = unwrap_union_for_value(&v, u, types) {
                coerce_core_for_ir_type(v, Some(arm), types)
            } else {
                v
            }
        }
        (other, _) => other,
    }
}

trait BigIntExactF64Ext {
    fn from_f64_exact(f: f64) -> Option<BigInt>;
}

impl BigIntExactF64Ext for BigInt {
    fn from_f64_exact(f: f64) -> Option<BigInt> {
        if !f.is_finite() || f.fract() != 0.0 {
            return None;
        }
        if f.abs() <= JS_MAX_SAFE_INT as f64 {
            return Some(BigInt::from(f as i64));
        }
        let s = js_num_str(f);
        s.parse::<BigInt>().ok()
    }
}

// ---------------- Stage 3 Expression Rewriter & Free Names ----------------

fn rewrite_stage3_expr(ex: &IrExpr) -> IrExpr {
    match ex {
        IrExpr::Lit(_)
        | IrExpr::Quantity { .. }
        | IrExpr::Name(_)
        | IrExpr::Ctx(_)
        | IrExpr::Referrers { .. }
        | IrExpr::Pattern(_) => ex.clone(),
        IrExpr::Template(parts) => IrExpr::Template(
            parts
                .iter()
                .map(|p| match p {
                    IrTemplatePart::Text(s) => IrTemplatePart::Text(s.clone()),
                    IrTemplatePart::Expr(e) => IrTemplatePart::Expr(rewrite_stage3_expr(e)),
                })
                .collect(),
        ),
        IrExpr::Obj(entries) => IrExpr::Obj(
            entries
                .iter()
                .map(|ent| match ent {
                    IrObjEntry::Kv { key, val } => IrObjEntry::Kv {
                        key: key.clone(),
                        val: rewrite_stage3_expr(val),
                    },
                    IrObjEntry::Spread(e) => IrObjEntry::Spread(rewrite_stage3_expr(e)),
                })
                .collect(),
        ),
        IrExpr::Arr(items) => IrExpr::Arr(
            items
                .iter()
                .map(|it| IrArrItem {
                    spread: it.spread,
                    expr: rewrite_stage3_expr(&it.expr),
                })
                .collect(),
        ),
        IrExpr::Comp { head, clauses } => IrExpr::Comp {
            head: Box::new(rewrite_stage3_expr(head)),
            clauses: clauses
                .iter()
                .map(|c| IrForClause {
                    v: c.v.clone(),
                    iter: rewrite_stage3_expr(&c.iter),
                    filters: c.filters.iter().map(rewrite_stage3_expr).collect(),
                })
                .collect(),
        },
        IrExpr::MapComp { key, val, clauses } => IrExpr::MapComp {
            key: Box::new(rewrite_stage3_expr(key)),
            val: Box::new(rewrite_stage3_expr(val)),
            clauses: clauses
                .iter()
                .map(|c| IrForClause {
                    v: c.v.clone(),
                    iter: rewrite_stage3_expr(&c.iter),
                    filters: c.filters.iter().map(rewrite_stage3_expr).collect(),
                })
                .collect(),
        },
        IrExpr::Bin { op, l, r } => IrExpr::Bin {
            op: op.clone(),
            l: Box::new(rewrite_stage3_expr(l)),
            r: Box::new(rewrite_stage3_expr(r)),
        },
        IrExpr::Un { op, x } => IrExpr::Un {
            op: op.clone(),
            x: Box::new(rewrite_stage3_expr(x)),
        },
        IrExpr::If { c, t, f } => IrExpr::If {
            c: Box::new(rewrite_stage3_expr(c)),
            t: Box::new(rewrite_stage3_expr(t)),
            f: Box::new(rewrite_stage3_expr(f)),
        },
        IrExpr::Lambda { params, body } => IrExpr::Lambda {
            params: params.clone(),
            body: Box::new(rewrite_stage3_expr(body)),
        },
        IrExpr::Call { fun, args } => IrExpr::Call {
            fun: Box::new(rewrite_stage3_expr(fun)),
            args: args.iter().map(rewrite_stage3_expr).collect(),
        },
        IrExpr::Member { x, name, safe } => {
            let rewritten_name = if let Some(prefix) = name.strip_suffix("$key") {
                format!("{prefix}__key")
            } else if let Some(prefix) = name.strip_suffix("$keys") {
                format!("{prefix}__keys")
            } else {
                name.clone()
            };
            IrExpr::Member {
                x: Box::new(rewrite_stage3_expr(x)),
                name: rewritten_name,
                safe: *safe,
            }
        }
        IrExpr::Index { x, i } => IrExpr::Index {
            x: Box::new(rewrite_stage3_expr(x)),
            i: Box::new(rewrite_stage3_expr(i)),
        },
        IrExpr::With { base, patch } => IrExpr::With {
            base: Box::new(rewrite_stage3_expr(base)),
            patch: Box::new(rewrite_stage3_expr(patch)),
        },
        IrExpr::Match { subject, arms } => IrExpr::Match {
            subject: Box::new(rewrite_stage3_expr(subject)),
            arms: arms
                .iter()
                .map(|a| IrMatchArm {
                    v: a.v.clone(),
                    ty: a.ty.clone(),
                    body: rewrite_stage3_expr(&a.body),
                })
                .collect(),
        },
    }
}

fn rewrite_stage3_tail(tail: &IrElseTail) -> IrElseTail {
    match tail {
        IrElseTail::Inline { severity, template } => IrElseTail::Inline {
            severity: *severity,
            template: template
                .iter()
                .map(|p| match p {
                    IrTemplatePart::Text(s) => IrTemplatePart::Text(s.clone()),
                    IrTemplatePart::Expr(e) => IrTemplatePart::Expr(rewrite_stage3_expr(e)),
                })
                .collect(),
        },
        IrElseTail::Ref { name, args } => IrElseTail::Ref {
            name: name.clone(),
            args: args.iter().map(rewrite_stage3_expr).collect(),
        },
    }
}

fn rewrite_stage3_members(members: &[IrMember]) -> Vec<IrMember> {
    members
        .iter()
        .map(|mem| {
            let body = match &mem.body {
                IrMemberBody::Assert { name, cond, tail } => IrMemberBody::Assert {
                    name: name.clone(),
                    cond: rewrite_stage3_expr(cond),
                    tail: tail.as_ref().map(rewrite_stage3_tail),
                },
                IrMemberBody::When { cond, body } => IrMemberBody::When {
                    cond: rewrite_stage3_expr(cond),
                    body: rewrite_stage3_members(body),
                },
                other => other.clone(),
            };
            IrMember {
                body,
                annotations: mem.annotations.clone(),
                origin: mem.origin.clone(),
            }
        })
        .collect()
}

fn collect_expr_free_names(ex: &IrExpr, bound: &HashSet<String>, out: &mut HashSet<String>) {
    match ex {
        IrExpr::Lit(_) | IrExpr::Quantity { .. } | IrExpr::Pattern(_) => {}
        IrExpr::Referrers { .. } => {
            out.insert("$referrers".into());
        }
        IrExpr::Ctx(name) => {
            out.insert(name.clone());
        }
        IrExpr::Name(name) => {
            if !bound.contains(name) {
                out.insert(name.clone());
            }
        }
        IrExpr::Template(parts) => {
            for p in parts {
                if let IrTemplatePart::Expr(e) = p {
                    collect_expr_free_names(e, bound, out);
                }
            }
        }
        IrExpr::Obj(entries) => {
            for ent in entries {
                match ent {
                    IrObjEntry::Kv { val, .. } => collect_expr_free_names(val, bound, out),
                    IrObjEntry::Spread(e) => collect_expr_free_names(e, bound, out),
                }
            }
        }
        IrExpr::Arr(items) => {
            for it in items {
                collect_expr_free_names(&it.expr, bound, out);
            }
        }
        IrExpr::Comp { head, clauses } => {
            let mut b = bound.clone();
            for cl in clauses {
                collect_expr_free_names(&cl.iter, &b, out);
                b.insert(cl.v.clone());
                for flt in &cl.filters {
                    collect_expr_free_names(flt, &b, out);
                }
            }
            collect_expr_free_names(head, &b, out);
        }
        IrExpr::MapComp { key, val, clauses } => {
            let mut b = bound.clone();
            for cl in clauses {
                collect_expr_free_names(&cl.iter, &b, out);
                b.insert(cl.v.clone());
                for flt in &cl.filters {
                    collect_expr_free_names(flt, &b, out);
                }
            }
            collect_expr_free_names(key, &b, out);
            collect_expr_free_names(val, &b, out);
        }
        IrExpr::Bin { l, r, .. } => {
            collect_expr_free_names(l, bound, out);
            collect_expr_free_names(r, bound, out);
        }
        IrExpr::Un { x, .. } => collect_expr_free_names(x, bound, out),
        IrExpr::If { c, t, f } => {
            collect_expr_free_names(c, bound, out);
            collect_expr_free_names(t, bound, out);
            collect_expr_free_names(f, bound, out);
        }
        IrExpr::Lambda { params, body } => {
            let mut b = bound.clone();
            for p in params {
                b.insert(p.clone());
            }
            collect_expr_free_names(body, &b, out);
        }
        IrExpr::Call { fun, args } => {
            collect_expr_free_names(fun, bound, out);
            for a in args {
                collect_expr_free_names(a, bound, out);
            }
        }
        IrExpr::Member { x, .. } => collect_expr_free_names(x, bound, out),
        IrExpr::Index { x, i } => {
            collect_expr_free_names(x, bound, out);
            collect_expr_free_names(i, bound, out);
        }
        IrExpr::With { base, patch } => {
            collect_expr_free_names(base, bound, out);
            collect_expr_free_names(patch, bound, out);
        }
        IrExpr::Match { subject, arms } => {
            collect_expr_free_names(subject, bound, out);
            for a in arms {
                let mut b = bound.clone();
                b.insert(a.v.clone());
                collect_expr_free_names(&a.body, &b, out);
            }
        }
    }
}

fn members_free_names(members: &[IrMember]) -> HashSet<String> {
    let mut out = HashSet::new();
    let empty = HashSet::new();
    fn walk(list: &[IrMember], empty: &HashSet<String>, out: &mut HashSet<String>) {
        for m in list {
            match &m.body {
                IrMemberBody::Assert { cond, tail, .. } => {
                    collect_expr_free_names(cond, empty, out);
                    if let Some(t) = tail {
                        match t {
                            IrElseTail::Inline { template, .. } => {
                                for p in template {
                                    if let IrTemplatePart::Expr(e) = p {
                                        collect_expr_free_names(e, empty, out);
                                    }
                                }
                            }
                            IrElseTail::Ref { args, .. } => {
                                for a in args {
                                    collect_expr_free_names(a, empty, out);
                                }
                            }
                        }
                    }
                }
                IrMemberBody::When { cond, body } => {
                    collect_expr_free_names(cond, empty, out);
                    walk(body, empty, out);
                }
                _ => {}
            }
        }
    }
    walk(members, &empty, &mut out);
    out
}

// ---------------- Persistent Entity Identity, Scoping, Indexing & Key Formatting ----------------

#[derive(Clone)]
struct EntityIdSpecInternal {
    key_fields: Vec<String>,
    scope: IdentityScope,
    separator: String,
    ref_deps: IndexMap<String, String>,
    scalar_tags_needed: HashMap<String, bool>,
}

#[derive(Clone)]
struct IndexedEntity {
    entity_type: String,
    key: String,
    path: String,
    raw_value: CoreValue,
    ty: IrType,
}

#[derive(Default)]
struct SnapshotEntityIndex {
    by_type: IndexMap<String, IndexMap<String, IndexedEntity>>,
    by_path: HashMap<String, IndexedEntity>,
    duplicates: Vec<TransitionIssue>,
}

fn is_eligible_key_scalar_ir(
    ty: &IrType,
    types: &IndexMap<String, IrType>,
    seen: &mut HashSet<String>,
) -> bool {
    match ty {
        IrType::Prim(p) => matches!(p.as_str(), "string" | "int" | "uint" | "bool"),
        IrType::Lit(IrScalar::Str(_) | IrScalar::Int(_) | IrScalar::Bool(_)) => true,
        IrType::Pattern(_) => true,
        IrType::Range { lo, hi, .. } => {
            matches!(lo, IrBound::Int(_)) || matches!(hi, IrBound::Int(_))
        }
        IrType::Union(arms) => {
            !arms.is_empty()
                && arms
                    .iter()
                    .all(|a| is_eligible_key_scalar_ir(a, types, seen))
        }
        IrType::Named { name, .. } => {
            if matches!(name.as_str(), "ref" | "quantity") {
                return false;
            }
            if matches!(name.as_str(), "string" | "int" | "uint" | "bool") {
                return true;
            }
            if !seen.insert(name.clone()) {
                return false;
            }
            types
                .get(name)
                .is_some_and(|t| is_eligible_key_scalar_ir(t, types, seen))
        }
        _ => false,
    }
}

fn is_union_scalar_key(ty: &IrType, types: &IndexMap<String, IrType>) -> bool {
    let Some(IrType::Union(arms)) = resolve_base_ir_type(ty, types) else {
        return false;
    };
    let mut kinds = HashSet::new();
    for a in arms {
        if is_int_like_ir(a, types, &mut HashSet::new()) {
            kinds.insert("int");
        } else if is_string_like_ir(a, types, &mut HashSet::new()) {
            kinds.insert("str");
        } else if is_prim_ir(a, "bool", types, &mut HashSet::new()) {
            kinds.insert("bool");
        }
    }
    kinds.len() > 1
}

fn is_numeric_or_quantity_ir(ty: &IrType, types: &IndexMap<String, IrType>) -> bool {
    if is_int_like_ir(ty, types, &mut HashSet::new())
        || is_float_like_ir(ty, types, &mut HashSet::new())
    {
        return true;
    }
    matches!(
        resolve_base_ir_type(ty, types),
        Some(IrType::Named { name, .. }) if name == "quantity"
    )
}

fn push_compile_err(
    issues: &mut Vec<TransitionIssue>,
    msg: impl Into<String>,
    path: impl Into<String>,
) {
    let mut iss = make_issue(TransitionPhase::Compile, IrSeverity::Error, msg, path, "$");
    iss.code = Some("E4001".into());
    issues.push(iss);
}

fn validate_and_order_identities(
    identities: &[TransitionIdentity],
    types: &IndexMap<String, IrType>,
) -> (
    IndexMap<String, EntityIdSpecInternal>,
    Vec<String>,
    Vec<TransitionIssue>,
) {
    let mut specs = IndexMap::new();
    let mut issues = Vec::new();
    let declared_types: HashSet<&str> = identities.iter().map(|i| i.entity_type.as_str()).collect();

    for (i, id_spec) in identities.iter().enumerate() {
        if specs.contains_key(&id_spec.entity_type) {
            push_compile_err(
                &mut issues,
                format!(
                    "duplicate identity declaration for type '{}'",
                    id_spec.entity_type
                ),
                format!("$.identities[{i}]"),
            );
            continue;
        }
        let target_ty = types.get(&id_spec.entity_type);
        let (found, members, _) = target_ty
            .map(|t| collect_record_members_from_ir_type(t, types))
            .unwrap_or((false, IndexMap::new(), false));
        if target_ty.is_none() || !found {
            push_compile_err(
                &mut issues,
                format!(
                    "identity target '{}' must name a record type in state_model",
                    id_spec.entity_type
                ),
                format!("$.identities[{i}].type"),
            );
            continue;
        }

        let mut ref_deps = IndexMap::new();
        let mut scalar_tags_needed = HashMap::new();
        let mut valid = true;

        for kf in &id_spec.key {
            let Some(mem) = members.get(kf) else {
                push_compile_err(
                    &mut issues,
                    format!(
                        "identity key field '{kf}' does not exist on '{}'",
                        id_spec.entity_type
                    ),
                    format!("$.identities[{i}].key"),
                );
                valid = false;
                continue;
            };
            if !matches!(
                mem.kind,
                MemberFieldKind::Required | MemberFieldKind::Defaulted | MemberFieldKind::Derived
            ) {
                let kind_name = match mem.kind {
                    MemberFieldKind::Optional => "optional",
                    MemberFieldKind::Hidden => "hidden",
                    _ => "other",
                };
                push_compile_err(
                    &mut issues,
                    format!(
                        "identity key field '{}.{kf}' cannot be {kind_name}",
                        id_spec.entity_type
                    ),
                    format!("$.identities[{i}].key"),
                );
                valid = false;
                continue;
            }
            let Some(ref m_ty) = mem.ty else {
                push_compile_err(
                    &mut issues,
                    format!(
                        "identity key field '{}.{kf}' must have an explicit scalar or ref type",
                        id_spec.entity_type
                    ),
                    format!("$.identities[{i}].key"),
                );
                valid = false;
                continue;
            };
            if let Some(ref_target) = find_ref_target_type_name(m_ty, types, &mut HashSet::new()) {
                if !declared_types.contains(ref_target.as_str()) {
                    push_compile_err(
                        &mut issues,
                        format!(
                            "identity key ref '{}.{kf}' targets '{ref_target}' which has no declared identity",
                            id_spec.entity_type
                        ),
                        format!("$.identities[{i}].key"),
                    );
                    valid = false;
                } else {
                    ref_deps.insert(kf.clone(), ref_target);
                }
            } else if !is_eligible_key_scalar_ir(m_ty, types, &mut HashSet::new()) {
                push_compile_err(
                    &mut issues,
                    format!(
                        "identity key field '{}.{kf}' must be a non-float, non-nullable scalar or ref to a keyed entity",
                        id_spec.entity_type
                    ),
                    format!("$.identities[{i}].key"),
                );
                valid = false;
            } else {
                scalar_tags_needed.insert(kf.clone(), is_union_scalar_key(m_ty, types));
            }
        }

        if valid {
            specs.insert(
                id_spec.entity_type.clone(),
                EntityIdSpecInternal {
                    key_fields: id_spec.key.clone(),
                    scope: id_spec.scope,
                    separator: id_spec.separator.clone().unwrap_or_else(|| "/".into()),
                    ref_deps,
                    scalar_tags_needed,
                },
            );
        }
    }

    let mut visit: HashMap<String, u8> = HashMap::new();
    let mut topo_order = Vec::with_capacity(specs.len());
    fn dfs(
        name: &str,
        specs: &IndexMap<String, EntityIdSpecInternal>,
        visit: &mut HashMap<String, u8>,
        topo_order: &mut Vec<String>,
        issues: &mut Vec<TransitionIssue>,
    ) -> bool {
        let state = visit.get(name).copied().unwrap_or(0);
        if state == 2 {
            return true;
        }
        if state == 1 {
            return false;
        }
        visit.insert(name.to_string(), 1);
        if let Some(spec) = specs.get(name) {
            for dep in spec.ref_deps.values() {
                if !dfs(dep, specs, visit, topo_order, issues) {
                    push_compile_err(
                        issues,
                        format!("identity key reference cycle involving '{name}' -> '{dep}'"),
                        "$.identities",
                    );
                    return false;
                }
            }
        }
        visit.insert(name.to_string(), 2);
        topo_order.push(name.to_string());
        true
    }
    let names: Vec<String> = specs.keys().cloned().collect();
    for name in names {
        if visit.get(&name).copied().unwrap_or(0) == 0 {
            dfs(&name, &specs, &mut visit, &mut topo_order, &mut issues);
        }
    }

    (specs, topo_order, issues)
}

#[derive(Clone)]
struct RawEntityOcc {
    entity_type: String,
    segs: SegPath,
    path: String,
    val: CoreValue,
    ty: IrType,
    parent_path: Option<String>,
    parent_fallback_path: String,
    depth: usize,
}

#[allow(clippy::too_many_arguments)]
fn collect_entity_occurrences(
    val: &CoreValue,
    ty: Option<&IrType>,
    types: &IndexMap<String, IrType>,
    id_types: &HashSet<&str>,
    segs: &[Seg],
    parent_occ_path: Option<&str>,
    parent_container_path: &str,
    depth: usize,
    out: &mut Vec<RawEntityOcc>,
) {
    let Some(t) = ty else {
        return;
    };
    match t {
        IrType::Named { name, .. } => {
            if matches!(name.as_str(), "ref" | "quantity") {
                return;
            }
            let cur_path = path_str(segs, None);
            let mut next_parent = parent_occ_path;
            if id_types.contains(name.as_str()) && matches!(val, CoreValue::Object(_)) {
                out.push(RawEntityOcc {
                    entity_type: name.clone(),
                    segs: segs.to_vec(),
                    path: cur_path.clone(),
                    val: val.clone(),
                    ty: t.clone(),
                    parent_path: parent_occ_path.map(str::to_string),
                    parent_fallback_path: parent_container_path.to_string(),
                    depth,
                });
                next_parent = Some(out.last().expect("pushed").path.as_str());
                // Avoid holding mutable borrow across recursion via owned parent path
                let owned_parent = next_parent.map(str::to_string);
                if let Some(target) = types.get(name) {
                    collect_entity_occurrences(
                        val,
                        Some(target),
                        types,
                        id_types,
                        segs,
                        owned_parent.as_deref(),
                        parent_container_path,
                        depth + 1,
                        out,
                    );
                }
                return;
            }
            if let Some(target) = types.get(name) {
                collect_entity_occurrences(
                    val,
                    Some(target),
                    types,
                    id_types,
                    segs,
                    next_parent,
                    parent_container_path,
                    depth + 1,
                    out,
                );
            }
        }
        IrType::Union(_) => {
            if let Some(arm) = unwrap_union_for_value(val, t, types) {
                collect_entity_occurrences(
                    val,
                    Some(arm),
                    types,
                    id_types,
                    segs,
                    parent_occ_path,
                    parent_container_path,
                    depth,
                    out,
                );
            }
        }
        IrType::Isect(_) | IrType::Record { .. } => {
            let CoreValue::Object(entries) = val else {
                return;
            };
            let (found, members, _) = collect_record_members_from_ir_type(t, types);
            if !found {
                return;
            }
            let cur_path = path_str(segs, None);
            for (k, v) in entries {
                if let Some(mem) = members.get(k) {
                    if let Some(ref fty) = mem.ty {
                        let next_segs = append_seg_path(segs, Seg::Name(Rc::from(k.as_str())));
                        collect_entity_occurrences(
                            v,
                            Some(fty),
                            types,
                            id_types,
                            &next_segs,
                            parent_occ_path,
                            &cur_path,
                            depth + 1,
                            out,
                        );
                    }
                }
            }
        }
        IrType::Array { elem, .. } => {
            let CoreValue::Array(items) = val else {
                return;
            };
            let container_path = path_str(segs, None);
            for (i, item) in items.iter().enumerate() {
                let next_segs = append_seg_path(segs, Seg::Idx(i));
                collect_entity_occurrences(
                    item,
                    Some(elem),
                    types,
                    id_types,
                    &next_segs,
                    parent_occ_path,
                    &container_path,
                    depth + 1,
                    out,
                );
            }
        }
        IrType::Map { val: mval, .. } => {
            let CoreValue::Object(entries) = val else {
                return;
            };
            let container_path = path_str(segs, None);
            for (k, v) in entries {
                let next_segs = append_seg_path(segs, Seg::Key(Rc::from(k.as_str())));
                collect_entity_occurrences(
                    v,
                    Some(mval),
                    types,
                    id_types,
                    &next_segs,
                    parent_occ_path,
                    &container_path,
                    depth + 1,
                    out,
                );
            }
        }
        _ => {}
    }
}

fn strip_synthetic_ref_root(raw: &str) -> String {
    for prefix in ["before", "after", "__next"] {
        if raw == prefix {
            return "$".into();
        }
        if let Some(rest) = raw.strip_prefix(prefix) {
            if rest.starts_with('.') || rest.starts_with('[') {
                return format!("${rest}");
            }
        }
    }
    raw.to_string()
}

fn normalize_ref_path_root(raw: &str, root_replacement: &str) -> String {
    if raw == "$" {
        return root_replacement.to_string();
    }
    if raw.starts_with("$.") || raw.starts_with("$[") {
        return format!("{root_replacement}{}", &raw[1..]);
    }
    raw.to_string()
}

fn encode_tagged_key_part(val: &CoreValue) -> String {
    match val {
        CoreValue::Str(s) => format!("str:{s}"),
        CoreValue::Int(i) => format!("int:{i}"),
        CoreValue::Bool(b) => format!("bool:{}", if *b { "true" } else { "false" }),
        CoreValue::Float(f) => format!(
            "flt:{}",
            canonical_float(*f).unwrap_or_else(|_| js_num_str(*f))
        ),
        CoreValue::Null => "null".into(),
        other => core_value_to_json(other).unwrap_or_default(),
    }
}

fn encode_bare_key_part(val: &CoreValue) -> String {
    match val {
        CoreValue::Str(s) => s.clone(),
        CoreValue::Int(i) => i.to_string(),
        CoreValue::Bool(b) => if *b { "true" } else { "false" }.into(),
        other => encode_tagged_key_part(other),
    }
}

fn index_snapshot_entities(
    snapshot: &CoreValue,
    root_ty: &IrType,
    types: &IndexMap<String, IrType>,
    specs: &IndexMap<String, EntityIdSpecInternal>,
    topo_order: &[String],
    contract_name: &str,
    phase: TransitionPhase,
) -> SnapshotEntityIndex {
    let mut idx = SnapshotEntityIndex::default();
    for t_name in topo_order {
        idx.by_type.insert(t_name.clone(), IndexMap::new());
    }
    let id_types: HashSet<&str> = topo_order.iter().map(String::as_str).collect();
    let mut raw_occs = Vec::new();
    let root_segs = vec![Seg::Name(Rc::from("$"))];
    collect_entity_occurrences(
        snapshot,
        Some(root_ty),
        types,
        &id_types,
        &root_segs,
        None,
        "$",
        0,
        &mut raw_occs,
    );

    let rank_map: HashMap<&str, usize> = topo_order
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();
    raw_occs.sort_by(|a, b| {
        let ra = rank_map.get(a.entity_type.as_str()).copied().unwrap_or(0);
        let rb = rank_map.get(b.entity_type.as_str()).copied().unwrap_or(0);
        ra.cmp(&rb)
            .then_with(|| a.depth.cmp(&b.depth))
            .then_with(|| cmp_path(&a.segs, &b.segs))
    });

    let scope_prefix = if phase == TransitionPhase::BeforeState {
        "before"
    } else {
        "after"
    };
    let mut occ_by_path: HashMap<String, IndexedEntity> = HashMap::new();

    for occ in raw_occs {
        let CoreValue::Object(ref entries) = occ.val else {
            continue;
        };
        let Some(spec) = specs.get(&occ.entity_type) else {
            continue;
        };
        let entry_map: HashMap<&str, &CoreValue> =
            entries.iter().map(|(k, v)| (k.as_str(), v)).collect();
        let mut local_parts = Vec::with_capacity(spec.key_fields.len());

        if spec.key_fields.len() == 1 {
            let kf = &spec.key_fields[0];
            let kv = entry_map.get(kf.as_str()).copied();
            if let Some(_ref_target) = spec.ref_deps.get(kf) {
                if let Some(CoreValue::Str(ref_s)) = kv {
                    let norm = strip_synthetic_ref_root(ref_s);
                    let target_key = occ_by_path.get(&norm).map_or(norm, |t| t.key.clone());
                    local_parts.push(target_key);
                } else {
                    local_parts.push(String::new());
                }
            } else if let Some(v) = kv {
                let tagged = spec.scalar_tags_needed.get(kf).copied().unwrap_or(false);
                local_parts.push(if tagged {
                    encode_tagged_key_part(v)
                } else {
                    encode_bare_key_part(v)
                });
            } else {
                local_parts.push(String::new());
            }
        } else {
            for kf in &spec.key_fields {
                let kv = entry_map.get(kf.as_str()).copied();
                if let Some(_ref_target) = spec.ref_deps.get(kf) {
                    if let Some(CoreValue::Str(ref_s)) = kv {
                        let norm = strip_synthetic_ref_root(ref_s);
                        let target_key = occ_by_path.get(&norm).map_or(norm, |t| t.key.clone());
                        local_parts.push(format!("ref:{target_key}"));
                    } else {
                        local_parts.push(String::new());
                    }
                } else if let Some(v) = kv {
                    local_parts.push(encode_tagged_key_part(v));
                } else {
                    local_parts.push(String::new());
                }
            }
        }

        let local_key = if local_parts.len() == 1 {
            local_parts.into_iter().next().unwrap_or_default()
        } else {
            let parts_json: Vec<String> = local_parts.iter().map(|s| json_str(s)).collect();
            format!("[{}]", parts_json.join(","))
        };
        let effective_key = if spec.scope == IdentityScope::Parent {
            let parent_prefix = occ
                .parent_path
                .as_deref()
                .and_then(|pp| occ_by_path.get(pp))
                .map_or_else(|| occ.parent_fallback_path.clone(), |p| p.key.clone());
            format!("{parent_prefix}{}{local_key}", spec.separator)
        } else {
            local_key
        };

        let indexed = IndexedEntity {
            entity_type: occ.entity_type.clone(),
            key: effective_key.clone(),
            path: occ.path.clone(),
            raw_value: occ.val,
            ty: occ.ty,
        };

        let t_map = idx.by_type.entry(occ.entity_type.clone()).or_default();
        if let Some(existing) = t_map.get(&effective_key) {
            let path_scoped = scope_path_from_decl_path(Some(scope_prefix), &occ.path);
            let mut iss = make_issue(
                TransitionPhase::Identity,
                IrSeverity::Error,
                format!(
                    "duplicate entity identity for '{}' key {} (conflicts with {})",
                    occ.entity_type,
                    json_str(&effective_key),
                    existing.path
                ),
                path_scoped,
                &occ.path,
            );
            iss.code = Some("E6001".into());
            iss.id = Some(format!(
                "{contract_name}.{}.__unique_identity",
                occ.entity_type
            ));
            iss.before_path = Some(existing.path.clone());
            iss.after_path = Some(occ.path.clone());
            iss.entity = Some(EntityIssueRef {
                entity_type: occ.entity_type.clone(),
                key: effective_key,
            });
            idx.duplicates.push(iss);
        } else {
            t_map.insert(effective_key, indexed.clone());
        }
        idx.by_path.insert(occ.path.clone(), indexed.clone());
        occ_by_path.insert(occ.path, indexed);
    }

    idx.duplicates = sort_transition_issues(&idx.duplicates);
    idx
}

fn normalize_core_value_for_identity_diff(
    val: &CoreValue,
    ty: Option<&IrType>,
    types: &IndexMap<String, IrType>,
    by_path: &HashMap<String, IndexedEntity>,
    skip_derived: bool,
) -> CoreValue {
    let Some(t) = ty else {
        return val.clone();
    };
    match t {
        IrType::Named { name, .. } => {
            if name == "ref" {
                if let CoreValue::Str(s) = val {
                    let norm = strip_synthetic_ref_root(s);
                    if let Some(target) = by_path.get(&norm) {
                        return CoreValue::Object(vec![
                            ("__id_ref".into(), CoreValue::Bool(true)),
                            ("type".into(), CoreValue::Str(target.entity_type.clone())),
                            ("key".into(), CoreValue::Str(target.key.clone())),
                        ]);
                    }
                    return CoreValue::Object(vec![
                        ("__raw_ref".into(), CoreValue::Bool(true)),
                        ("path".into(), CoreValue::Str(norm)),
                    ]);
                }
                return val.clone();
            }
            if name == "quantity" {
                return val.clone();
            }
            normalize_core_value_for_identity_diff(
                val,
                types.get(name),
                types,
                by_path,
                skip_derived,
            )
        }
        IrType::Union(arms) => {
            if let CoreValue::Str(s) = val {
                let has_ref = arms.iter().any(|a| {
                    matches!(a, IrType::Named { name, .. } if name == "ref")
                        || find_ref_target_type_name(a, types, &mut HashSet::new()).is_some()
                });
                if has_ref {
                    let norm = strip_synthetic_ref_root(s);
                    if let Some(target) = by_path.get(&norm) {
                        return CoreValue::Object(vec![
                            ("__id_ref".into(), CoreValue::Bool(true)),
                            ("type".into(), CoreValue::Str(target.entity_type.clone())),
                            ("key".into(), CoreValue::Str(target.key.clone())),
                        ]);
                    }
                }
            }
            if let Some(arm) = unwrap_union_for_value(val, t, types) {
                normalize_core_value_for_identity_diff(val, Some(arm), types, by_path, skip_derived)
            } else {
                val.clone()
            }
        }
        IrType::Array { elem, .. } => match val {
            CoreValue::Array(items) => CoreValue::Array(
                items
                    .iter()
                    .map(|it| {
                        normalize_core_value_for_identity_diff(
                            it,
                            Some(elem),
                            types,
                            by_path,
                            skip_derived,
                        )
                    })
                    .collect(),
            ),
            other => other.clone(),
        },
        IrType::Map { val: mval, .. } => match val {
            CoreValue::Object(entries) => CoreValue::Object(
                entries
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            normalize_core_value_for_identity_diff(
                                v,
                                Some(mval),
                                types,
                                by_path,
                                skip_derived,
                            ),
                        )
                    })
                    .collect(),
            ),
            other => other.clone(),
        },
        IrType::Record { .. } | IrType::Isect(_) => match val {
            CoreValue::Object(entries) => {
                let (_, members, _) = collect_record_members_from_ir_type(t, types);
                CoreValue::Object(
                    entries
                        .iter()
                        .filter(|(k, _)| {
                            let kind = members.get(k).map(|m| m.kind);
                            kind != Some(MemberFieldKind::Hidden)
                                && (!skip_derived || kind != Some(MemberFieldKind::Derived))
                        })
                        .map(|(k, v)| {
                            let fty = members.get(k).and_then(|m| m.ty.as_ref());
                            (
                                k.clone(),
                                normalize_core_value_for_identity_diff(
                                    v,
                                    fty,
                                    types,
                                    by_path,
                                    skip_derived,
                                ),
                            )
                        })
                        .collect(),
                )
            }
            other => other.clone(),
        },
        _ => val.clone(),
    }
}

fn diff_entity_fields(
    before_ent: &IndexedEntity,
    after_ent: &IndexedEntity,
    types: &IndexMap<String, IrType>,
    before_by_path: &HashMap<String, IndexedEntity>,
    after_by_path: &HashMap<String, IndexedEntity>,
) -> Vec<String> {
    let (CoreValue::Object(be), CoreValue::Object(ae)) =
        (&before_ent.raw_value, &after_ent.raw_value)
    else {
        return Vec::new();
    };
    let (_, members, _) = collect_record_members_from_ir_type(&before_ent.ty, types);
    let b_map: IndexMap<&str, &CoreValue> = be.iter().map(|(k, v)| (k.as_str(), v)).collect();
    let a_map: IndexMap<&str, &CoreValue> = ae.iter().map(|(k, v)| (k.as_str(), v)).collect();
    let mut keys: Vec<&str> = b_map.keys().copied().collect();
    for &k in a_map.keys() {
        if !b_map.contains_key(k) {
            keys.push(k);
        }
    }
    let mut modified = Vec::new();
    for k in keys {
        let mem = members.get(k);
        if mem.is_some_and(|m| m.kind == MemberFieldKind::Hidden) {
            continue;
        }
        let bv = b_map.get(k).copied();
        let av = a_map.get(k).copied();
        match (bv, av) {
            (None, None) => {}
            (None, Some(_)) | (Some(_), None) => modified.push(k.to_string()),
            (Some(b), Some(a)) => {
                let nb = normalize_core_value_for_identity_diff(
                    b,
                    mem.and_then(|m| m.ty.as_ref()),
                    types,
                    before_by_path,
                    false,
                );
                let na = normalize_core_value_for_identity_diff(
                    a,
                    mem.and_then(|m| m.ty.as_ref()),
                    types,
                    after_by_path,
                    false,
                );
                if core_value_to_json(&nb).ok() != core_value_to_json(&na).ok() {
                    modified.push(k.to_string());
                }
            }
        }
    }
    modified.sort();
    modified
}

// ---------------- Diff API & DiffView ----------------

/// Status classification of an entity between `before` and `after` snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntityDiffStatus {
    /// Newly created entity.
    Added,
    /// Deleted entity.
    Removed,
    /// Matched entity whose container path changed while all fields remained equal.
    Moved,
    /// Matched entity whose fields changed while remaining at the same path.
    Modified,
    /// Matched entity whose path and at least one field changed.
    MovedAndModified,
    /// Matched entity identical in path and normalized value.
    Unchanged,
}

impl EntityDiffStatus {
    /// Canonical lowercase wire status string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Removed => "removed",
            Self::Moved => "moved",
            Self::Modified => "modified",
            Self::MovedAndModified => "moved_and_modified",
            Self::Unchanged => "unchanged",
        }
    }
}

/// Diff record for a single persistent entity instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityDiffItem {
    /// Entity record type name (`type` on wire).
    pub entity_type: String,
    /// Canonical entity key.
    pub key: String,
    /// Change classification.
    pub status: EntityDiffStatus,
    /// Whether the entity moved between container paths.
    pub moved: bool,
    /// Whether any non-hidden field value changed.
    pub modified: bool,
    /// Canonical path in `before` (`None` if added).
    pub before_path: Option<String>,
    /// Canonical path in `after` (`None` if removed).
    pub after_path: Option<String>,
    /// Sorted list of modified field names (`modified_fields`).
    pub modified_fields: Vec<String>,
}

/// Per-entity-type buckets inside [`StateDiff::by_type`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EntityTypeDiffGroup {
    /// Newly added entities of this type.
    pub added: Vec<EntityDiffItem>,
    /// Removed entities of this type.
    pub removed: Vec<EntityDiffItem>,
    /// Matched entities whose path changed (includes `moved_and_modified`).
    pub moved: Vec<EntityDiffItem>,
    /// Matched entities with modified fields (includes `moved_and_modified`).
    pub modified: Vec<EntityDiffItem>,
    /// Matched entities with identical path and normalized fields.
    pub unchanged: Vec<EntityDiffItem>,
}

/// Structural & identity-aware diff between two snapshots.
#[derive(Debug, Clone, PartialEq)]
pub struct StateDiff {
    /// `true` when both snapshots bound without error.
    pub ok: bool,
    /// `true` iff `before_hash == after_hash`.
    pub stuttering: bool,
    /// `true` iff `before_hash != after_hash`.
    pub has_changes: bool,
    /// Canonical SHA-256 hex digest of `before`.
    pub before_hash: String,
    /// Canonical SHA-256 hex digest of `after`.
    pub after_hash: String,
    /// Entities grouped by entity type name in topological order.
    pub by_type: IndexMap<String, EntityTypeDiffGroup>,
    /// Flat ordered list of changed entities (`added`, `removed`, `moved`, `modified`, `moved_and_modified`).
    pub changes: Vec<EntityDiffItem>,
    /// Validation or identity diagnostics gathered while computing the diff.
    pub issues: Vec<TransitionIssue>,
}

fn compute_state_diff_from_indexed(
    before_hash: &str,
    after_hash: &str,
    before_idx: &SnapshotEntityIndex,
    after_idx: &SnapshotEntityIndex,
    topo_order: &[String],
    types: &IndexMap<String, IrType>,
    issues: Vec<TransitionIssue>,
) -> StateDiff {
    let mut by_type = IndexMap::new();
    let mut changes = Vec::new();

    for t_name in topo_order {
        let b_map = before_idx.by_type.get(t_name);
        let a_map = after_idx.by_type.get(t_name);
        let mut group = EntityTypeDiffGroup::default();

        let mut keys_set: BTreeSet<&str> = BTreeSet::new();
        if let Some(m) = b_map {
            keys_set.extend(m.keys().map(String::as_str));
        }
        if let Some(m) = a_map {
            keys_set.extend(m.keys().map(String::as_str));
        }

        for key in keys_set {
            let b_ent = b_map.and_then(|m| m.get(key));
            let a_ent = a_map.and_then(|m| m.get(key));
            match (b_ent, a_ent) {
                (None, Some(a)) => {
                    let item = EntityDiffItem {
                        entity_type: t_name.clone(),
                        key: key.to_string(),
                        status: EntityDiffStatus::Added,
                        moved: false,
                        modified: false,
                        before_path: None,
                        after_path: Some(a.path.clone()),
                        modified_fields: Vec::new(),
                    };
                    changes.push(item.clone());
                    group.added.push(item);
                }
                (Some(b), None) => {
                    let item = EntityDiffItem {
                        entity_type: t_name.clone(),
                        key: key.to_string(),
                        status: EntityDiffStatus::Removed,
                        moved: false,
                        modified: false,
                        before_path: Some(b.path.clone()),
                        after_path: None,
                        modified_fields: Vec::new(),
                    };
                    changes.push(item.clone());
                    group.removed.push(item);
                }
                (Some(b), Some(a)) => {
                    let moved = b.path != a.path;
                    let modified_fields =
                        diff_entity_fields(b, a, types, &before_idx.by_path, &after_idx.by_path);
                    let modified = !modified_fields.is_empty();
                    let status = match (moved, modified) {
                        (true, true) => EntityDiffStatus::MovedAndModified,
                        (true, false) => EntityDiffStatus::Moved,
                        (false, true) => EntityDiffStatus::Modified,
                        (false, false) => EntityDiffStatus::Unchanged,
                    };
                    let item = EntityDiffItem {
                        entity_type: t_name.clone(),
                        key: key.to_string(),
                        status,
                        moved,
                        modified,
                        before_path: Some(b.path.clone()),
                        after_path: Some(a.path.clone()),
                        modified_fields,
                    };
                    if moved {
                        group.moved.push(item.clone());
                    }
                    if modified {
                        group.modified.push(item.clone());
                    }
                    if moved || modified {
                        changes.push(item);
                    } else {
                        group.unchanged.push(item);
                    }
                }
                (None, None) => {}
            }
        }
        by_type.insert(t_name.clone(), group);
    }

    let sorted_issues = sort_transition_issues(&issues);
    StateDiff {
        ok: !has_error_issues(&sorted_issues),
        stuttering: before_hash == after_hash,
        has_changes: before_hash != after_hash,
        before_hash: before_hash.to_string(),
        after_hash: after_hash.to_string(),
        by_type,
        changes,
        issues: sorted_issues,
    }
}

fn diff_to_core_value(diff: &StateDiff, topo_order: &[String]) -> CoreValue {
    let mut entries = vec![
        ("stuttering".to_string(), CoreValue::Bool(diff.stuttering)),
        ("has_changes".into(), CoreValue::Bool(diff.has_changes)),
        (
            "before_hash".into(),
            CoreValue::Str(diff.before_hash.clone()),
        ),
        ("after_hash".into(), CoreValue::Str(diff.after_hash.clone())),
    ];
    for t_name in topo_order {
        let grp = diff.by_type.get(t_name).cloned().unwrap_or_default();
        let keys_arr = |items: &[EntityDiffItem]| {
            CoreValue::Array(
                items
                    .iter()
                    .map(|x| CoreValue::Str(x.key.clone()))
                    .collect(),
            )
        };
        entries.push((
            t_name.clone(),
            CoreValue::Object(vec![
                ("added".into(), keys_arr(&grp.added)),
                ("removed".into(), keys_arr(&grp.removed)),
                ("moved".into(), keys_arr(&grp.moved)),
                ("modified".into(), keys_arr(&grp.modified)),
                ("unchanged".into(), keys_arr(&grp.unchanged)),
            ]),
        ));
    }
    CoreValue::Object(entries)
}

// ---------------- Cross-state View Types (`StateView`, `EntityView`, `CandidateView`, `DiffView`) ----------------

fn rt_to_ir_type(rt: &RT) -> Option<IrType> {
    match &rt.k {
        RTk::Prim(p) => Some(IrType::Prim(p.clone())),
        RTk::Lit(v) => match v {
            Value::Null => Some(IrType::Lit(IrScalar::Null)),
            Value::Bool(b) => Some(IrType::Lit(IrScalar::Bool(*b))),
            Value::Int(n) => Some(IrType::Lit(IrScalar::Int(n.to_big().to_string()))),
            Value::Float(f) => canonical_float(*f)
                .ok()
                .map(|s| IrType::Lit(IrScalar::Float(s))),
            Value::Str(s) => Some(IrType::Lit(IrScalar::Str(s.to_string()))),
            _ => None,
        },
        RTk::Arr { elem, .. } => Some(IrType::Array {
            elem: Box::new(rt_to_ir_type(elem)?),
            lo: None,
            hi: None,
            excl: false,
        }),
        RTk::Map { key, val } => Some(IrType::Map {
            key: Box::new(rt_to_ir_type(key)?),
            val: Box::new(rt_to_ir_type(val)?),
        }),
        RTk::Ref(target) => Some(IrType::Named {
            name: "ref".into(),
            args: vec![rt_to_ir_type(target)?],
            preds: Vec::new(),
            ext: None,
        }),
        RTk::Union(arms_cell) => {
            let arms = arms_cell.borrow();
            let mut out = Vec::with_capacity(arms.len());
            for a in arms.iter() {
                out.push(rt_to_ir_type(a)?);
            }
            Some(IrType::Union(out))
        }
        RTk::Rec(_) => rt.name.borrow().as_ref().map(|n| IrType::Named {
            name: n.clone(),
            args: Vec::new(),
            preds: Vec::new(),
            ext: None,
        }),
        _ => None,
    }
}

fn resolve_derived_field_type_from_model(
    model: &CompiledModel,
    rec_name: Option<&str>,
    field_name: &str,
) -> Option<IrType> {
    let rn = rec_name?;
    let ast = TypeAst::Named {
        name: rn.to_string(),
        args: Vec::new(),
        preds: None,
        ext: None,
        loc: None,
    };
    let rt = model.linked_entry().env.resolve(&ast, None).ok()?;
    let RTk::Rec(rec_ty) = &rt.k else {
        return None;
    };
    let mems = rec_ty.members.borrow();
    let mem = mems.iter().find(|m| m.name == field_name)?;
    mem.ty.as_ref().and_then(rt_to_ir_type)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    State,
    Entity,
    Candidate,
}

struct BuiltViews {
    view_decls: Vec<IrDecl>,
    prefix: &'static str,
    state_types: IndexMap<String, IrType>,
}

impl BuiltViews {
    fn map_name(&self, orig: &str) -> String {
        format!("{}{orig}", self.prefix)
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        mode: ViewMode,
        prefix: &'static str,
        state_decls: &[IrDecl],
        state_types: &IndexMap<String, IrType>,
        state_model: &CompiledModel,
        id_types: &HashSet<&str>,
        ref_target_override: Option<&BuiltViews>,
    ) -> Self {
        let mut renamed: HashSet<String> = HashSet::new();
        let mut visiting: HashSet<String> = HashSet::new();
        let mut extra_decls: Vec<IrDecl> = Vec::new();
        let mut ctx = ViewBuilderCtx {
            mode,
            prefix,
            state_decls,
            state_types,
            state_model,
            id_types,
            ref_target_override,
            renamed: &mut renamed,
            visiting: &mut visiting,
            extra_decls: &mut extra_decls,
        };
        for d in state_decls {
            if let IrDeclBody::Type { name, .. } = &d.body {
                ctx.ensure_named_view(name);
            }
        }
        Self {
            view_decls: extra_decls,
            prefix,
            state_types: state_types.clone(),
        }
    }

    fn rewrite_type(
        &self,
        ty: &IrType,
        state_model: &CompiledModel,
        id_types: &HashSet<&str>,
    ) -> IrType {
        rewrite_view_type_simple(
            ViewMode::State,
            self.prefix,
            &self.state_types,
            state_model,
            id_types,
            ty,
            None,
        )
    }
}

struct ViewBuilderCtx<'a> {
    mode: ViewMode,
    prefix: &'a str,
    state_decls: &'a [IrDecl],
    state_types: &'a IndexMap<String, IrType>,
    state_model: &'a CompiledModel,
    id_types: &'a HashSet<&'a str>,
    ref_target_override: Option<&'a BuiltViews>,
    renamed: &'a mut HashSet<String>,
    visiting: &'a mut HashSet<String>,
    extra_decls: &'a mut Vec<IrDecl>,
}

impl<'a> ViewBuilderCtx<'a> {
    fn map_name(&self, orig: &str) -> String {
        format!("{}{orig}", self.prefix)
    }

    fn direct_ref_shape(&self, ty: &IrType) -> (bool, bool, bool, bool) {
        let Some(base) = resolve_base_ir_type(ty, self.state_types) else {
            return (false, false, false, false);
        };
        if let IrType::Named { name, .. } = base {
            if name == "ref" {
                let tn = find_ref_target_type_name(base, self.state_types, &mut HashSet::new());
                if tn.as_deref().is_none_or(|n| self.id_types.contains(n)) {
                    return (true, false, false, false);
                }
            }
        }
        if let IrType::Union(arms) = base {
            let non_null: Vec<&IrType> = arms
                .iter()
                .filter(|a| !is_null_ir(a, self.state_types, &mut HashSet::new()))
                .collect();
            let has_null = arms
                .iter()
                .any(|a| is_null_ir(a, self.state_types, &mut HashSet::new()));
            if non_null.len() == 1 {
                if let IrType::Named { name, .. } = non_null[0] {
                    if name == "ref" {
                        let tn = find_ref_target_type_name(
                            non_null[0],
                            self.state_types,
                            &mut HashSet::new(),
                        );
                        if tn.as_deref().is_none_or(|n| self.id_types.contains(n)) {
                            return (true, has_null, false, false);
                        }
                    }
                }
            }
        }
        if let IrType::Array { elem, .. } = base {
            if find_ref_target_type_name(elem, self.state_types, &mut HashSet::new()).is_some() {
                return (false, false, true, false);
            }
        }
        if let IrType::Map { val, .. } = base {
            if find_ref_target_type_name(val, self.state_types, &mut HashSet::new()).is_some() {
                return (false, false, false, true);
            }
        }
        (false, false, false, false)
    }

    fn ensure_named_view(&mut self, name: &str) {
        if self.renamed.contains(name) || self.visiting.contains(name) {
            return;
        }
        self.visiting.insert(name.to_string());
        let v_name = self.map_name(name);
        self.renamed.insert(name.to_string());
        if let Some(orig) = self
            .state_decls
            .iter()
            .find(|d| matches!(&d.body, IrDeclBody::Type { name: tn, .. } if tn == name))
        {
            if let IrDeclBody::Type { params, ty, .. } = &orig.body {
                let rewritten = self.rewrite_type(ty, Some(name));
                self.extra_decls.push(IrDecl {
                    body: IrDeclBody::Type {
                        name: v_name,
                        params: params.clone(),
                        ty: rewritten,
                        tail: None,
                    },
                    exported: false,
                    annotations: Vec::new(),
                    origin: None,
                });
            }
        }
        self.visiting.remove(name);
    }

    fn rewrite_type(&mut self, ty: &IrType, enclosing_rec: Option<&str>) -> IrType {
        match ty {
            IrType::Prim(p) => {
                if self.mode == ViewMode::Candidate && p == "uint" {
                    IrType::Prim("int".into())
                } else {
                    ty.clone()
                }
            }
            IrType::Lit(_) => ty.clone(),
            IrType::Range { lo, hi, .. } => {
                if self.mode == ViewMode::Candidate {
                    let is_flt = matches!(lo, IrBound::Float(_)) || matches!(hi, IrBound::Float(_));
                    IrType::Prim(if is_flt { "float" } else { "int" }.into())
                } else {
                    ty.clone()
                }
            }
            IrType::Pattern(_) => {
                if self.mode == ViewMode::Candidate {
                    IrType::Prim("string".into())
                } else {
                    ty.clone()
                }
            }
            IrType::Array { elem, lo, hi, excl } => IrType::Array {
                elem: Box::new(self.rewrite_type(elem, enclosing_rec)),
                lo: lo.clone(),
                hi: hi.clone(),
                excl: *excl,
            },
            IrType::Map { key, val } => IrType::Map {
                key: Box::new(self.rewrite_type(key, None)),
                val: Box::new(self.rewrite_type(val, enclosing_rec)),
            },
            IrType::Union(arms) => IrType::Union(
                arms.iter()
                    .map(|a| self.rewrite_type(a, enclosing_rec))
                    .collect(),
            ),
            IrType::Isect(arms) => IrType::Isect(
                arms.iter()
                    .map(|a| self.rewrite_type(a, enclosing_rec))
                    .collect(),
            ),
            IrType::Func { params, ret } => IrType::Func {
                params: params.iter().map(|p| self.rewrite_type(p, None)).collect(),
                ret: Box::new(self.rewrite_type(ret, None)),
            },
            IrType::Named {
                name,
                args,
                preds,
                ext,
            } => {
                if name == "quantity" {
                    return ty.clone();
                }
                if self.mode == ViewMode::Candidate
                    && matches!(
                        name.as_str(),
                        "int" | "uint" | "float" | "string" | "bool" | "null"
                    )
                {
                    return IrType::Prim(if name == "uint" { "int" } else { name.as_str() }.into());
                }
                if name == "ref" {
                    let target_arg = if let Some(first_arg) = args.first() {
                        if let Some(ov) = self.ref_target_override {
                            ov.rewrite_type(first_arg, self.state_model, self.id_types)
                        } else {
                            self.rewrite_type(first_arg, None)
                        }
                    } else {
                        IrType::Prim("string".into())
                    };
                    let ref_ty = IrType::Named {
                        name: "ref".into(),
                        args: vec![target_arg],
                        preds: Vec::new(),
                        ext: None,
                    };
                    if self.mode == ViewMode::Candidate {
                        return IrType::Union(vec![IrType::Prim("string".into()), ref_ty]);
                    }
                    return ref_ty;
                }
                if self.state_types.contains_key(name) {
                    self.ensure_named_view(name);
                    let r_args: Vec<IrType> =
                        args.iter().map(|a| self.rewrite_type(a, None)).collect();
                    let r_ext = ext
                        .as_ref()
                        .map(|e| Box::new(self.rewrite_type(e, Some(name.as_str()))));
                    return IrType::Named {
                        name: self.map_name(name),
                        args: r_args,
                        preds: if self.mode != ViewMode::Candidate {
                            preds.clone()
                        } else {
                            Vec::new()
                        },
                        ext: r_ext,
                    };
                }
                ty.clone()
            }
            IrType::Record { members, open } => {
                let mut out = Vec::new();
                let mut saw_derived = false;
                self.walk_record_members(members, enclosing_rec, &mut out, &mut saw_derived);
                IrType::Record {
                    members: out,
                    open: if self.mode == ViewMode::Candidate {
                        *open || saw_derived
                    } else {
                        *open
                    },
                }
            }
        }
    }

    fn walk_record_members(
        &mut self,
        mems: &[IrMember],
        enclosing_rec: Option<&str>,
        out: &mut Vec<IrMember>,
        saw_derived: &mut bool,
    ) {
        for mem in mems {
            match &mem.body {
                IrMemberBody::Assert { .. } | IrMemberBody::Context { .. } => continue,
                IrMemberBody::When { body, .. } => {
                    self.walk_record_members(body, enclosing_rec, out, saw_derived);
                }
                IrMemberBody::Hidden { .. } => {
                    *saw_derived = true;
                }
                IrMemberBody::Derived { name, ty, .. } => {
                    *saw_derived = true;
                    if self.mode != ViewMode::Candidate {
                        let resolved = ty.clone().or_else(|| {
                            resolve_derived_field_type_from_model(
                                self.state_model,
                                enclosing_rec,
                                name,
                            )
                        });
                        if let Some(dt) = resolved {
                            out.push(IrMember {
                                body: IrMemberBody::Required {
                                    name: name.clone(),
                                    ty: self.rewrite_type(&dt, enclosing_rec),
                                },
                                annotations: Vec::new(),
                                origin: None,
                            });
                        }
                    }
                }
                IrMemberBody::Required { name, ty }
                | IrMemberBody::Optional { name, ty }
                | IrMemberBody::Defaulted { name, ty, .. } => {
                    let r_ty = self.rewrite_type(ty, enclosing_rec);
                    let body = match &mem.body {
                        IrMemberBody::Defaulted { expr, .. }
                            if self.mode == ViewMode::Candidate =>
                        {
                            IrMemberBody::Defaulted {
                                name: name.clone(),
                                ty: r_ty,
                                expr: expr.clone(),
                            }
                        }
                        IrMemberBody::Optional { .. } => IrMemberBody::Optional {
                            name: name.clone(),
                            ty: r_ty,
                        },
                        _ => IrMemberBody::Required {
                            name: name.clone(),
                            ty: r_ty,
                        },
                    };
                    out.push(IrMember {
                        body,
                        annotations: Vec::new(),
                        origin: None,
                    });

                    if self.mode == ViewMode::Entity {
                        let (single_ref, nullable, arr_ref, map_ref) = self.direct_ref_shape(ty);
                        let is_opt = matches!(&mem.body, IrMemberBody::Optional { .. });
                        if single_ref {
                            let helper_ty = if nullable || is_opt {
                                IrType::Union(vec![
                                    IrType::Prim("string".into()),
                                    IrType::Prim("null".into()),
                                ])
                            } else {
                                IrType::Prim("string".into())
                            };
                            out.push(IrMember {
                                body: IrMemberBody::Required {
                                    name: format!("{name}__key"),
                                    ty: helper_ty,
                                },
                                annotations: Vec::new(),
                                origin: None,
                            });
                        } else if arr_ref {
                            out.push(IrMember {
                                body: IrMemberBody::Required {
                                    name: format!("{name}__keys"),
                                    ty: IrType::Array {
                                        elem: Box::new(IrType::Prim("string".into())),
                                        lo: None,
                                        hi: None,
                                        excl: false,
                                    },
                                },
                                annotations: Vec::new(),
                                origin: None,
                            });
                        } else if map_ref {
                            out.push(IrMember {
                                body: IrMemberBody::Required {
                                    name: format!("{name}__keys"),
                                    ty: IrType::Map {
                                        key: Box::new(IrType::Prim("string".into())),
                                        val: Box::new(IrType::Prim("string".into())),
                                    },
                                },
                                annotations: Vec::new(),
                                origin: None,
                            });
                        }
                    }
                }
            }
        }
    }
}

fn rewrite_view_type_simple(
    mode: ViewMode,
    prefix: &str,
    state_types: &IndexMap<String, IrType>,
    state_model: &CompiledModel,
    id_types: &HashSet<&str>,
    ty: &IrType,
    enclosing: Option<&str>,
) -> IrType {
    let mut dummy_ren = HashSet::new();
    let mut dummy_vis = HashSet::new();
    let mut dummy_decls = Vec::new();
    let mut ctx = ViewBuilderCtx {
        mode,
        prefix,
        state_decls: &[],
        state_types,
        state_model,
        id_types,
        ref_target_override: None,
        renamed: &mut dummy_ren,
        visiting: &mut dummy_vis,
        extra_decls: &mut dummy_decls,
    };
    ctx.rewrite_type(ty, enclosing)
}

fn build_projected_core_value(
    val: &CoreValue,
    ty: Option<&IrType>,
    types: &IndexMap<String, IrType>,
    by_path: &HashMap<String, IndexedEntity>,
    root_replacement: &str,
    include_key_helpers: bool,
) -> CoreValue {
    let Some(t) = ty else {
        return val.clone();
    };
    match t {
        IrType::Named { name, .. } => {
            if name == "ref" {
                return match val {
                    CoreValue::Str(s) => CoreValue::Str(normalize_ref_path_root(
                        &strip_synthetic_ref_root(s),
                        root_replacement,
                    )),
                    other => other.clone(),
                };
            }
            if name == "quantity" {
                return val.clone();
            }
            if let Some(target) = types.get(name) {
                build_projected_core_value(
                    val,
                    Some(target),
                    types,
                    by_path,
                    root_replacement,
                    include_key_helpers,
                )
            } else {
                val.clone()
            }
        }
        IrType::Union(arms) => {
            if let CoreValue::Str(s) = val {
                let has_ref = arms.iter().any(|a| {
                    matches!(a, IrType::Named { name, .. } if name == "ref")
                        || find_ref_target_type_name(a, types, &mut HashSet::new()).is_some()
                });
                if has_ref {
                    return CoreValue::Str(normalize_ref_path_root(
                        &strip_synthetic_ref_root(s),
                        root_replacement,
                    ));
                }
            }
            if let Some(arm) = unwrap_union_for_value(val, t, types) {
                build_projected_core_value(
                    val,
                    Some(arm),
                    types,
                    by_path,
                    root_replacement,
                    include_key_helpers,
                )
            } else {
                val.clone()
            }
        }
        IrType::Array { elem, .. } => match val {
            CoreValue::Array(items) => CoreValue::Array(
                items
                    .iter()
                    .map(|it| {
                        build_projected_core_value(
                            it,
                            Some(elem),
                            types,
                            by_path,
                            root_replacement,
                            include_key_helpers,
                        )
                    })
                    .collect(),
            ),
            other => other.clone(),
        },
        IrType::Map { val: mval, .. } => match val {
            CoreValue::Object(entries) => CoreValue::Object(
                entries
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            build_projected_core_value(
                                v,
                                Some(mval),
                                types,
                                by_path,
                                root_replacement,
                                include_key_helpers,
                            ),
                        )
                    })
                    .collect(),
            ),
            other => other.clone(),
        },
        IrType::Record { .. } | IrType::Isect(_) => {
            let CoreValue::Object(entries) = val else {
                return val.clone();
            };
            let (_, members, _) = collect_record_members_from_ir_type(t, types);
            let val_map: HashMap<&str, &CoreValue> =
                entries.iter().map(|(k, v)| (k.as_str(), v)).collect();
            let mut out = Vec::with_capacity(entries.len() + 4);
            for (k, v) in entries {
                let mem = members.get(k);
                if mem.is_some_and(|m| m.kind == MemberFieldKind::Hidden) {
                    continue;
                }
                out.push((
                    k.clone(),
                    build_projected_core_value(
                        v,
                        mem.and_then(|m| m.ty.as_ref()),
                        types,
                        by_path,
                        root_replacement,
                        include_key_helpers,
                    ),
                ));
            }
            if include_key_helpers {
                for (f_name, mem) in &members {
                    if !matches!(
                        mem.kind,
                        MemberFieldKind::Required
                            | MemberFieldKind::Optional
                            | MemberFieldKind::Defaulted
                    ) {
                        continue;
                    }
                    let Some(ref fty) = mem.ty else {
                        continue;
                    };
                    let Some(f_base) = resolve_base_ir_type(fty, types) else {
                        continue;
                    };
                    let raw_field_val = val_map.get(f_name.as_str()).copied();
                    let is_single_ref = matches!(f_base, IrType::Named { name, .. } if name == "ref")
                        || find_ref_target_type_name(f_base, types, &mut HashSet::new()).is_some()
                        || matches!(f_base, IrType::Union(arms) if arms.iter().any(|a| find_ref_target_type_name(a, types, &mut HashSet::new()).is_some()));
                    if is_single_ref {
                        let key_val = if let Some(CoreValue::Str(s)) = raw_field_val {
                            by_path
                                .get(&strip_synthetic_ref_root(s))
                                .map_or(CoreValue::Null, |ent| CoreValue::Str(ent.key.clone()))
                        } else {
                            CoreValue::Null
                        };
                        out.push((format!("{f_name}__key"), key_val));
                    } else if let IrType::Array { elem, .. } = f_base {
                        if find_ref_target_type_name(elem, types, &mut HashSet::new()).is_some() {
                            let mut items = Vec::new();
                            if let Some(CoreValue::Array(arr)) = raw_field_val {
                                for ev in arr {
                                    if let CoreValue::Str(s) = ev {
                                        if let Some(ent) = by_path.get(&strip_synthetic_ref_root(s))
                                        {
                                            items.push(CoreValue::Str(ent.key.clone()));
                                        }
                                    }
                                }
                            }
                            out.push((format!("{f_name}__keys"), CoreValue::Array(items)));
                        }
                    } else if let IrType::Map { val: mv, .. } = f_base {
                        if find_ref_target_type_name(mv, types, &mut HashSet::new()).is_some() {
                            let mut kv = Vec::new();
                            if let Some(CoreValue::Object(map_entries)) = raw_field_val {
                                for (mk, mv_val) in map_entries {
                                    if let CoreValue::Str(s) = mv_val {
                                        if let Some(ent) = by_path.get(&strip_synthetic_ref_root(s))
                                        {
                                            kv.push((mk.clone(), CoreValue::Str(ent.key.clone())));
                                        }
                                    }
                                }
                            }
                            out.push((format!("{f_name}__keys"), CoreValue::Object(kv)));
                        }
                    }
                }
            }
            CoreValue::Object(out)
        }
        _ => val.clone(),
    }
}

fn build_entities_map_core_value(
    idx: &SnapshotEntityIndex,
    topo_order: &[String],
    types: &IndexMap<String, IrType>,
    root_replacement: &str,
) -> CoreValue {
    let mut top = Vec::with_capacity(topo_order.len());
    for t_name in topo_order {
        let mut map_entries = Vec::new();
        if let Some(t_map) = idx.by_type.get(t_name) {
            for (key, ent) in t_map {
                map_entries.push((
                    key.clone(),
                    build_projected_core_value(
                        &ent.raw_value,
                        Some(&ent.ty),
                        types,
                        &idx.by_path,
                        root_replacement,
                        true,
                    ),
                ));
            }
        }
        top.push((t_name.clone(), CoreValue::Object(map_entries)));
    }
    CoreValue::Object(top)
}

fn prepare_candidate_for_state_model(
    val: &CoreValue,
    ty: Option<&IrType>,
    types: &IndexMap<String, IrType>,
) -> CoreValue {
    let Some(t) = ty else {
        return val.clone();
    };
    match t {
        IrType::Named { name, .. } => {
            if name == "ref" {
                return match val {
                    CoreValue::Str(s) => CoreValue::Str(strip_synthetic_ref_root(s)),
                    other => other.clone(),
                };
            }
            if name == "quantity" {
                return val.clone();
            }
            if let Some(target) = types.get(name) {
                prepare_candidate_for_state_model(val, Some(target), types)
            } else {
                val.clone()
            }
        }
        IrType::Union(arms) => {
            if let CoreValue::Str(s) = val {
                let has_ref = arms.iter().any(|a| {
                    matches!(a, IrType::Named { name, .. } if name == "ref")
                        || find_ref_target_type_name(a, types, &mut HashSet::new()).is_some()
                });
                if has_ref {
                    return CoreValue::Str(strip_synthetic_ref_root(s));
                }
            }
            if let Some(arm) = unwrap_union_for_value(val, t, types) {
                prepare_candidate_for_state_model(val, Some(arm), types)
            } else {
                val.clone()
            }
        }
        IrType::Array { elem, .. } => match val {
            CoreValue::Array(items) => CoreValue::Array(
                items
                    .iter()
                    .map(|it| prepare_candidate_for_state_model(it, Some(elem), types))
                    .collect(),
            ),
            other => other.clone(),
        },
        IrType::Map { val: mval, .. } => match val {
            CoreValue::Object(entries) => CoreValue::Object(
                entries
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            prepare_candidate_for_state_model(v, Some(mval), types),
                        )
                    })
                    .collect(),
            ),
            other => other.clone(),
        },
        IrType::Record { .. } | IrType::Isect(_) => {
            let CoreValue::Object(entries) = val else {
                return val.clone();
            };
            let (_, members, _) = collect_record_members_from_ir_type(t, types);
            let mut out = Vec::with_capacity(entries.len());
            for (k, v) in entries {
                let mem = members.get(k);
                if mem.is_some_and(|m| {
                    matches!(m.kind, MemberFieldKind::Derived | MemberFieldKind::Hidden)
                }) {
                    continue;
                }
                out.push((
                    k.clone(),
                    prepare_candidate_for_state_model(v, mem.and_then(|m| m.ty.as_ref()), types),
                ));
            }
            CoreValue::Object(out)
        }
        _ => val.clone(),
    }
}

// ---------------- Shared Declarations, Model Info, Diff/Entity IR Builders ----------------

fn rewrite_type_refs(ty: &IrType, rename: &HashMap<String, String>) -> IrType {
    match ty {
        IrType::Array { elem, lo, hi, excl } => IrType::Array {
            elem: Box::new(rewrite_type_refs(elem, rename)),
            lo: lo.clone(),
            hi: hi.clone(),
            excl: *excl,
        },
        IrType::Map { key, val } => IrType::Map {
            key: Box::new(rewrite_type_refs(key, rename)),
            val: Box::new(rewrite_type_refs(val, rename)),
        },
        IrType::Union(arms) => {
            IrType::Union(arms.iter().map(|a| rewrite_type_refs(a, rename)).collect())
        }
        IrType::Isect(arms) => {
            IrType::Isect(arms.iter().map(|a| rewrite_type_refs(a, rename)).collect())
        }
        IrType::Func { params, ret } => IrType::Func {
            params: params
                .iter()
                .map(|p| rewrite_type_refs(p, rename))
                .collect(),
            ret: Box::new(rewrite_type_refs(ret, rename)),
        },
        IrType::Record { members, open } => IrType::Record {
            members: members
                .iter()
                .map(|m| rewrite_member_type_refs(m, rename))
                .collect(),
            open: *open,
        },
        IrType::Named {
            name,
            args,
            preds,
            ext,
        } => IrType::Named {
            name: rename.get(name).cloned().unwrap_or_else(|| name.clone()),
            args: args.iter().map(|a| rewrite_type_refs(a, rename)).collect(),
            preds: preds.clone(),
            ext: ext.as_ref().map(|e| Box::new(rewrite_type_refs(e, rename))),
        },
        _ => ty.clone(),
    }
}

fn rewrite_member_type_refs(mem: &IrMember, rename: &HashMap<String, String>) -> IrMember {
    let body = match &mem.body {
        IrMemberBody::Required { name, ty } => IrMemberBody::Required {
            name: name.clone(),
            ty: rewrite_type_refs(ty, rename),
        },
        IrMemberBody::Optional { name, ty } => IrMemberBody::Optional {
            name: name.clone(),
            ty: rewrite_type_refs(ty, rename),
        },
        IrMemberBody::Defaulted { name, ty, expr } => IrMemberBody::Defaulted {
            name: name.clone(),
            ty: rewrite_type_refs(ty, rename),
            expr: expr.clone(),
        },
        IrMemberBody::Derived { name, ty, expr } => IrMemberBody::Derived {
            name: name.clone(),
            ty: ty.as_ref().map(|t| rewrite_type_refs(t, rename)),
            expr: expr.clone(),
        },
        IrMemberBody::Hidden { name, ty, expr } => IrMemberBody::Hidden {
            name: name.clone(),
            ty: ty.as_ref().map(|t| rewrite_type_refs(t, rename)),
            expr: expr.clone(),
        },
        IrMemberBody::Context { variable, ty } => IrMemberBody::Context {
            variable: variable.clone(),
            ty: rewrite_type_refs(ty, rename),
        },
        IrMemberBody::When { cond, body } => IrMemberBody::When {
            cond: cond.clone(),
            body: body
                .iter()
                .map(|b| rewrite_member_type_refs(b, rename))
                .collect(),
        },
        IrMemberBody::Assert { .. } => mem.body.clone(),
    };
    IrMember {
        body,
        annotations: mem.annotations.clone(),
        origin: mem.origin.clone(),
    }
}

fn merge_shared_decls(
    state_decls: &[IrDecl],
    event_decls: &[IrDecl],
    extra_diagnostics: &[IrDecl],
) -> (Vec<IrDecl>, HashMap<String, String>) {
    let mut out = Vec::new();
    let mut existing: HashMap<String, IrDecl> = HashMap::new();
    let mut event_rename = HashMap::new();

    fn decl_key(d: &IrDecl) -> Option<(String, String)> {
        match &d.body {
            IrDeclBody::Type { name, .. } => Some(("type".into(), name.clone())),
            IrDeclBody::Const { name, .. } => Some(("const".into(), name.clone())),
            IrDeclBody::Func { name, .. } => Some(("func".into(), name.clone())),
            IrDeclBody::Diagnostic { name, .. } => Some(("diagnostic".into(), name.clone())),
            IrDeclBody::Dimension { name, .. } => Some(("dimension".into(), name.clone())),
            IrDeclBody::Unit { name, .. } => Some(("unit".into(), name.clone())),
            _ => None,
        }
    }

    for d in state_decls {
        if matches!(d.body, IrDeclBody::Input { .. } | IrDeclBody::Output { .. }) {
            continue;
        }
        out.push(d.clone());
        if let Some((kind, name)) = decl_key(d) {
            existing.insert(format!("{kind}:{name}"), d.clone());
        }
    }

    for d in event_decls {
        if let IrDeclBody::Type { name, ty, .. } = &d.body {
            if let Some(prev) = existing.get(&format!("type:{name}")) {
                if let IrDeclBody::Type { ty: prev_ty, .. } = &prev.body {
                    if ir_type_to_json(prev_ty) != ir_type_to_json(ty) {
                        event_rename.insert(name.clone(), format!("__evt_{name}"));
                    }
                }
            }
        }
    }

    for d in event_decls {
        if matches!(d.body, IrDeclBody::Input { .. } | IrDeclBody::Output { .. }) {
            continue;
        }
        if let IrDeclBody::Type {
            name,
            params,
            ty,
            tail,
        } = &d.body
        {
            if let Some(renamed) = event_rename.get(name) {
                out.push(IrDecl {
                    body: IrDeclBody::Type {
                        name: renamed.clone(),
                        params: params.clone(),
                        ty: rewrite_type_refs(ty, &event_rename),
                        tail: tail.clone(),
                    },
                    exported: d.exported,
                    annotations: d.annotations.clone(),
                    origin: None,
                });
                continue;
            }
            if existing.contains_key(&format!("type:{name}")) {
                continue;
            }
            let nd = IrDecl {
                body: IrDeclBody::Type {
                    name: name.clone(),
                    params: params.clone(),
                    ty: rewrite_type_refs(ty, &event_rename),
                    tail: tail.clone(),
                },
                exported: d.exported,
                annotations: d.annotations.clone(),
                origin: None,
            };
            existing.insert(format!("type:{name}"), nd.clone());
            out.push(nd);
            continue;
        }
        if let Some((kind, name)) = decl_key(d) {
            let k = format!("{kind}:{name}");
            if existing.contains_key(&k) {
                continue;
            }
            existing.insert(k, d.clone());
        }
        out.push(d.clone());
    }

    for d in extra_diagnostics {
        if let IrDeclBody::Diagnostic { name, .. } = &d.body {
            let k = format!("diagnostic:{name}");
            if let std::collections::hash_map::Entry::Vacant(e) = existing.entry(k) {
                e.insert(d.clone());
                out.push(d.clone());
            }
        }
    }

    (out, event_rename)
}

struct RootModelInfo {
    wrapper_key: String,
    strip_root: String,
    root_type: IrType,
    decls: Vec<IrDecl>,
    types: IndexMap<String, IrType>,
    normalized_envelope: IrEnvelope,
}

fn extract_root_model_info(
    env: &IrEnvelope,
    preferred_type_name: Option<&str>,
) -> Option<RootModelInfo> {
    let entry_mod = env.modules.iter().find(|m| m.id == env.entry)?;
    let decls = entry_mod.declarations.clone();
    let mut types = IndexMap::new();
    let mut inputs: Vec<(String, IrType)> = Vec::new();
    let mut last_type_name: Option<String> = None;

    for d in &decls {
        match &d.body {
            IrDeclBody::Type { name, ty, .. } => {
                types.insert(name.clone(), ty.clone());
                last_type_name = Some(name.clone());
            }
            IrDeclBody::Input { name, ty, .. } => {
                inputs.push((name.clone(), ty.clone()));
            }
            _ => {}
        }
    }

    let state_input = inputs
        .iter()
        .find(|(n, _)| n == "state")
        .or_else(|| inputs.iter().find(|(n, _)| n == "__value"))
        .or_else(|| {
            if inputs.len() == 1 {
                inputs.first()
            } else {
                None
            }
        });

    if let Some(pref) = preferred_type_name {
        let matches_input = state_input
            .is_some_and(|(_, t)| matches!(t, IrType::Named { name, .. } if name == pref));
        if !types.contains_key(pref) && !matches_input {
            return None;
        }
        let synth_type = IrType::Named {
            name: pref.to_string(),
            args: Vec::new(),
            preds: Vec::new(),
            ext: None,
        };
        if let Some((in_name, _)) = state_input {
            return Some(RootModelInfo {
                wrapper_key: in_name.clone(),
                strip_root: in_name.clone(),
                root_type: synth_type,
                decls,
                types,
                normalized_envelope: env.clone(),
            });
        }
        let mut norm_env = env.clone();
        if let Some(m) = norm_env.modules.iter_mut().find(|m| m.id == env.entry) {
            m.declarations.push(IrDecl {
                body: IrDeclBody::Input {
                    name: "state".into(),
                    ty: synth_type.clone(),
                    fallback: None,
                },
                exported: true,
                annotations: Vec::new(),
                origin: None,
            });
        }
        return Some(RootModelInfo {
            wrapper_key: "state".into(),
            strip_root: "state".into(),
            root_type: synth_type,
            decls,
            types,
            normalized_envelope: norm_env,
        });
    }

    if let Some((in_name, in_ty)) = state_input {
        return Some(RootModelInfo {
            wrapper_key: in_name.clone(),
            strip_root: in_name.clone(),
            root_type: in_ty.clone(),
            decls,
            types,
            normalized_envelope: env.clone(),
        });
    }

    if let Some(last_nm) = last_type_name {
        let synth_type = IrType::Named {
            name: last_nm,
            args: Vec::new(),
            preds: Vec::new(),
            ext: None,
        };
        let mut norm_env = env.clone();
        if let Some(m) = norm_env.modules.iter_mut().find(|m| m.id == env.entry) {
            m.declarations.push(IrDecl {
                body: IrDeclBody::Input {
                    name: "__value".into(),
                    ty: synth_type.clone(),
                    fallback: None,
                },
                exported: true,
                annotations: Vec::new(),
                origin: None,
            });
        }
        return Some(RootModelInfo {
            wrapper_key: "__value".into(),
            strip_root: "__value".into(),
            root_type: synth_type,
            decls,
            types,
            normalized_envelope: norm_env,
        });
    }

    None
}

fn eval_model(
    model: &CompiledModel,
    raw_inputs: IndexMap<String, CoreValue>,
    outputs: Vec<String>,
) -> EvaluateResult {
    let inputs = raw_inputs
        .into_iter()
        .map(|(k, v)| (k, CoreInput::Value(v)))
        .collect();
    model.evaluate_value_only(&EvaluateOptions { inputs, outputs })
}

fn build_diff_root_ir_decls(topo_order: &[String]) -> (Vec<IrDecl>, IrType) {
    let mut decls = Vec::with_capacity(topo_order.len());
    let str_arr = IrType::Array {
        elem: Box::new(IrType::Prim("string".into())),
        lo: None,
        hi: None,
        excl: false,
    };
    let req_member = |name: &str, ty: IrType| IrMember {
        body: IrMemberBody::Required {
            name: name.into(),
            ty,
        },
        annotations: Vec::new(),
        origin: None,
    };
    let mut root_members = vec![
        req_member("stuttering", IrType::Prim("bool".into())),
        req_member("has_changes", IrType::Prim("bool".into())),
        req_member("before_hash", IrType::Prim("string".into())),
        req_member("after_hash", IrType::Prim("string".into())),
    ];
    for t_name in topo_order {
        let diff_type_name = format!("__Diff_{t_name}");
        decls.push(IrDecl {
            body: IrDeclBody::Type {
                name: diff_type_name.clone(),
                params: Vec::new(),
                ty: IrType::Record {
                    members: vec![
                        req_member("added", str_arr.clone()),
                        req_member("removed", str_arr.clone()),
                        req_member("moved", str_arr.clone()),
                        req_member("modified", str_arr.clone()),
                        req_member("unchanged", str_arr.clone()),
                    ],
                    open: false,
                },
                tail: None,
            },
            exported: false,
            annotations: Vec::new(),
            origin: None,
        });
        root_members.push(req_member(
            t_name,
            IrType::Named {
                name: diff_type_name,
                args: Vec::new(),
                preds: Vec::new(),
                ext: None,
            },
        ));
    }
    (
        decls,
        IrType::Record {
            members: root_members,
            open: false,
        },
    )
}

fn build_entities_map_ir_type(topo_order: &[String], view_prefix: &str) -> IrType {
    let members = topo_order
        .iter()
        .map(|t_name| IrMember {
            body: IrMemberBody::Required {
                name: t_name.clone(),
                ty: IrType::Map {
                    key: Box::new(IrType::Prim("string".into())),
                    val: Box::new(IrType::Named {
                        name: format!("{view_prefix}{t_name}"),
                        args: Vec::new(),
                        preds: Vec::new(),
                        ext: None,
                    }),
                },
            },
            annotations: Vec::new(),
            origin: None,
        })
        .collect();
    IrType::Record {
        members,
        open: false,
    }
}

fn compile_synthetic_phase_model(
    decls: Vec<IrDecl>,
    file_tag: &str,
    allow_extensions: &[String],
) -> (Option<CompiledModel>, Vec<TransitionIssue>) {
    let res = compile_model(
        &IrEnvelope {
            ir_version: IR_VERSION.into(),
            entry: file_tag.into(),
            modules: vec![IrModule {
                id: file_tag.into(),
                declarations: decls,
                origin: None,
            }],
            extensions: Vec::new(),
        },
        &CompileOptions {
            allow_extensions: allow_extensions.to_vec(),
        },
    );
    if !res.ok || res.model.is_none() {
        let issues = res
            .diagnostics
            .iter()
            .map(|d| core_diag_to_phase_issue(d, TransitionPhase::Compile, None, None, None, None))
            .collect();
        return (None, issues);
    }
    (res.model, Vec::new())
}

fn collect_diagnostic_names(decls: &[IrDecl]) -> HashSet<String> {
    let mut s = HashSet::new();
    for d in decls {
        if let IrDeclBody::Diagnostic { name, .. } = &d.body {
            s.insert(name.clone());
        }
    }
    s
}

fn normalize_assert_diag_id(
    diag: &CoreDiagnostic,
    scope_prefix: &str,
    diag_names: &HashSet<String>,
) -> Option<String> {
    let raw = diag.id.as_deref()?;
    let raw_after = match raw.find(':') {
        Some(i) => &raw[i + 1..],
        None => raw,
    };
    if diag_names.contains(raw_after) {
        return Some(raw_after.to_string());
    }
    let assert_part = match raw_after.find('.') {
        Some(i) => &raw_after[i + 1..],
        None => raw_after,
    };
    Some(format!("{scope_prefix}.{assert_part}"))
}

fn assertion_names_from_members(members: &[IrMember]) -> Vec<String> {
    let mut names = Vec::new();
    for m in members {
        match &m.body {
            IrMemberBody::Assert { name, .. } => names.push(name.clone()),
            IrMemberBody::When { body, .. } => names.extend(assertion_names_from_members(body)),
            _ => {}
        }
    }
    names
}

// ---------------- Merge, Result, Trace & Inspection Public Types ----------------

/// Strategy governing concurrent 3-way merge checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MergePolicy {
    /// Merge non-overlapping updates per entity key/field; report structural conflicts.
    DisjointEntityMerge,
    /// Fail if current base state hash differs from `expected_state_hash`.
    OptimisticSerialize,
    /// Delegate conflict resolution to `custom_resolver` or verify `candidate_merged`.
    CustomDomainResolver,
}

impl MergePolicy {
    /// Wire string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DisjointEntityMerge => "disjoint_entity_merge",
            Self::OptimisticSerialize => "optimistic_serialize",
            Self::CustomDomainResolver => "custom_domain_resolver",
        }
    }

    /// Parse a wire policy string.
    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "disjoint_entity_merge" => Some(Self::DisjointEntityMerge),
            "optimistic_serialize" => Some(Self::OptimisticSerialize),
            "custom_domain_resolver" => Some(Self::CustomDomainResolver),
            _ => None,
        }
    }
}

/// Kind of conflict detected during a 3-way concurrent state merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MergeConflictKind {
    /// Both branches modified the same field, scalar, or ref incompatibly.
    ModifyModify,
    /// One branch deleted an entity/map entry while the other branch modified it.
    DeleteModify,
    /// Both branches added the same entity key with differing content.
    AddAdd,
    /// Both branches reordered the same entity array differently.
    Reorder,
    /// Merged state violated an entity or global invariant.
    Invariant,
}

impl MergeConflictKind {
    /// Wire string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ModifyModify => "modify_modify",
            Self::DeleteModify => "delete_modify",
            Self::AddAdd => "add_add",
            Self::Reorder => "reorder",
            Self::Invariant => "invariant",
        }
    }
}

/// Detailed conflict entry reported by [`CompiledTransition::check_concurrent_merge`].
#[derive(Debug, Clone, PartialEq)]
pub struct MergeConflict {
    /// Conflict classification.
    pub kind: MergeConflictKind,
    /// Affected entity record type name (`type` on wire).
    pub entity_type: Option<String>,
    /// Affected entity key.
    pub key: Option<String>,
    /// Affected field name inside the entity or record.
    pub field: Option<String>,
    /// Canonical document path where the conflict occurred.
    pub path: String,
    /// Canonical declaration path.
    pub decl_path: String,
    /// Value/hash in common ancestor `base`.
    pub base: Option<CoreValue>,
    /// Value/order in `left` branch.
    pub left: Option<CoreValue>,
    /// Value/order in `right` branch.
    pub right: Option<CoreValue>,
    /// Human-readable description of the conflict.
    pub message: String,
}

/// Custom domain conflict resolver callback (`Fn(&MergeConflict) -> Option<CoreValue>`).
pub type CustomConflictResolver = Rc<dyn Fn(&MergeConflict) -> Option<CoreValue>>;

/// Options controlling [`CompiledTransition::check_concurrent_merge`].
#[derive(Clone, Default)]
pub struct CheckConcurrentMergeOptions {
    /// Conflict detection/resolution strategy (default [`MergePolicy::DisjointEntityMerge`]).
    pub policy: Option<MergePolicy>,
    /// Required base SHA-256 hash when `policy == Some(MergePolicy::OptimisticSerialize)`.
    pub expected_state_hash: Option<String>,
    /// Pre-merged candidate state to verify under `CustomDomainResolver`.
    pub candidate_merged: Option<CoreValue>,
    /// Per-conflict choice callback under `CustomDomainResolver`.
    pub custom_resolver: Option<CustomConflictResolver>,
    /// Enable incremental caching during validation/invariant checks (default `true`).
    pub incremental: Option<bool>,
}

/// Result returned by [`CompiledTransition::check_concurrent_merge`].
#[derive(Debug, Clone)]
pub struct MergeCheckResult<S = CoreValue> {
    /// `true` when zero unresolved conflicts and zero error issues occurred.
    pub ok: bool,
    /// Applied merge policy.
    pub policy: MergePolicy,
    /// Validated merged state when available.
    pub merged_state: Option<S>,
    /// SHA-256 hex digest of `merged_state`.
    pub merged_hash: Option<String>,
    /// Structural merge conflicts.
    pub conflicts: Vec<MergeConflict>,
    /// Ordered diagnostics/issues including invariant and frame conflict issues.
    pub issues: Vec<TransitionIssue>,
}

/// Options controlling [`CompiledTransition::validate_state`].
#[derive(Debug, Clone, Default)]
pub struct ValidateStateOptions {
    /// Strip input derived/hidden fields and recompute from `state_model` (default `false`).
    pub allow_derived_fields: Option<bool>,
}

/// Result returned by [`CompiledTransition::validate_state`].
#[derive(Debug, Clone)]
pub struct ValidateStateResult<S = CoreValue> {
    /// `true` when validation succeeded with zero error issues.
    pub ok: bool,
    /// `true` when the underlying model uses no extensions.
    pub portable: bool,
    /// Materialized canonical state when `ok` is `true`.
    pub value: Option<S>,
    /// Canonical SHA-256 hex digest when `ok` is `true`.
    pub hash: Option<String>,
    /// Ordered issues (errors, warnings, infos).
    pub issues: Vec<TransitionIssue>,
    /// Error-severity subset of `issues`.
    pub errors: Vec<TransitionIssue>,
    /// Warning-severity subset of `issues`.
    pub warnings: Vec<TransitionIssue>,
    /// Info-severity subset of `issues`.
    pub infos: Vec<TransitionIssue>,
}

/// Options controlling [`CompiledTransition::check_invariants`].
#[derive(Debug, Clone, Default)]
pub struct CheckInvariantsOptions {
    /// Enable incremental entity/snapshot caching (default `true`).
    pub incremental: Option<bool>,
}

/// Options controlling [`CompiledTransition::check`].
#[derive(Debug, Clone, Default)]
pub struct CheckTransitionOptions {
    /// Explicit transition name overriding tag/type dispatch.
    pub transition: Option<String>,
    /// Enable incremental caching (default `true`).
    pub incremental: Option<bool>,
    /// Enforce exact hash match against `compute()` for functional transitions (default `true`).
    pub enforce_deterministic_match: Option<bool>,
}

/// Options controlling [`CompiledTransition::apply`].
#[derive(Debug, Clone, Default)]
pub struct ApplyTransitionOptions {
    /// Explicit transition name overriding tag/type dispatch.
    pub transition: Option<String>,
    /// Enable incremental caching (default `true`).
    pub incremental: Option<bool>,
}

/// Unified result returned by [`CompiledTransition::apply`], [`CompiledTransition::check`],
/// and [`CompiledTransition::check_invariants`].
#[derive(Debug, Clone)]
pub struct TransitionResult<S = CoreValue> {
    /// `true` iff zero error issues occurred.
    pub ok: bool,
    /// `true` iff underlying models are extension-free.
    pub portable: bool,
    /// Selected transition name (if applicable).
    pub transition: Option<String>,
    /// SHA-256 hex digest of `before`.
    pub before_hash: Option<String>,
    /// SHA-256 hex digest of `after`.
    pub after_hash: Option<String>,
    /// `true` iff `before_hash == after_hash`.
    pub stuttering: Option<bool>,
    /// Validated `before` state.
    pub before_state: Option<S>,
    /// Validated `after` state (`Some` when `ok` is `true`).
    pub after_state: Option<S>,
    /// Entity-indexed diff between `before` and `after`.
    pub diff: Option<StateDiff>,
    /// All ordered issues.
    pub issues: Vec<TransitionIssue>,
    /// Error issues.
    pub errors: Vec<TransitionIssue>,
    /// Warning issues.
    pub warnings: Vec<TransitionIssue>,
    /// Info issues.
    pub infos: Vec<TransitionIssue>,
}

/// Trace step input accepted by [`CompiledTransition::simulate_trace`] and [`CompiledTransition::check_trace`].
#[derive(Debug, Clone)]
pub struct TraceStepInput {
    /// Event payload.
    pub event: CoreValue,
    /// Optional explicit transition name override.
    pub transition: Option<String>,
}

impl TraceStepInput {
    /// Wrap an event value with no explicit transition override.
    pub fn event_only(event: impl IntoCoreValue) -> Self {
        Self {
            event: event.into_core_value(),
            transition: None,
        }
    }

    /// Wrap an event value with an explicit transition override.
    pub fn with_transition(event: impl IntoCoreValue, transition: impl Into<String>) -> Self {
        Self {
            event: event.into_core_value(),
            transition: Some(transition.into()),
        }
    }
}

impl From<CoreValue> for TraceStepInput {
    fn from(event: CoreValue) -> Self {
        Self {
            event,
            transition: None,
        }
    }
}

/// Options controlling [`CompiledTransition::simulate_trace`].
#[derive(Debug, Clone, Default)]
pub struct SimulateTraceOptions {
    /// Maximum trace length allowed (`None` defaults to `steps.len()`).
    pub max_steps: Option<usize>,
    /// Stop execution after the first failing step (default `true`).
    pub stop_on_error: Option<bool>,
    /// Enable incremental caching across trace steps (default `true`).
    pub incremental: Option<bool>,
}

/// Options controlling [`CompiledTransition::check_trace`].
#[derive(Debug, Clone, Default)]
pub struct CheckTraceOptions {
    /// Enforce exact deterministic `compute()` hash match per functional step (default `true`).
    pub enforce_deterministic_match: Option<bool>,
    /// Enable incremental caching across trace steps (default `true`).
    pub incremental: Option<bool>,
}

/// Per-step entry inside [`TraceResult::steps`].
#[derive(Debug, Clone)]
pub struct TraceStepResult<S = CoreValue> {
    /// 0-based step index.
    pub index: usize,
    /// Whether this step succeeded.
    pub ok: bool,
    /// Dispatched transition name if resolved.
    pub transition: Option<String>,
    /// `before` state SHA-256 hex digest.
    pub before_hash: Option<String>,
    /// `after` state SHA-256 hex digest.
    pub after_hash: Option<String>,
    /// Whether `before_hash == after_hash`.
    pub stuttering: Option<bool>,
    /// Entity diff for this step.
    pub diff: Option<StateDiff>,
    /// Validated `after` state for this step.
    pub state: Option<S>,
    /// Issues attributed to this step.
    pub issues: Vec<TransitionIssue>,
}

/// Result returned by [`CompiledTransition::simulate_trace`] and [`CompiledTransition::check_trace`].
#[derive(Debug, Clone)]
pub struct TraceResult<S = CoreValue> {
    /// `true` iff trace verification/simulation completed with zero errors.
    pub ok: bool,
    /// Last valid state in `states`.
    pub final_state: Option<S>,
    /// SHA-256 hex digest of `final_state`.
    pub final_hash: Option<String>,
    /// Ordered sequence of validated state snapshots `[s_0, ...]`.
    pub states: Vec<S>,
    /// Matching SHA-256 hashes for `states`.
    pub hashes: Vec<String>,
    /// Per-step execution outcomes.
    pub steps: Vec<TraceStepResult<S>>,
    /// Combined ordered issues.
    pub issues: Vec<TransitionIssue>,
    /// Error issues.
    pub errors: Vec<TransitionIssue>,
    /// Warning issues.
    pub warnings: Vec<TransitionIssue>,
    /// Info issues.
    pub infos: Vec<TransitionIssue>,
}

/// Summary of a single transition rule inside [`TransitionInspection`].
#[derive(Debug, Clone)]
pub struct TransitionRuleSummary {
    /// Rule kind (`function` or `relation`).
    pub kind: TransitionKind,
    /// Whether `compute` is present.
    pub has_compute: bool,
    /// Declared precondition assertion names.
    pub preconditions: Vec<String>,
    /// Declared postcondition assertion names.
    pub postconditions: Vec<String>,
    /// Whether a frame policy is configured.
    pub has_frame: bool,
    /// Static dependency graphs for `precondition`, `compute`, and `postcondition`.
    pub dependencies: IndexMap<String, StaticDependencyGraph>,
}

/// Summary of a declared entity invariant inside [`TransitionInspection`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityInvariantSummary {
    /// Invariant kind (`immutable`, `monotonic`, `on_matched`, `on_added`, `on_removed`).
    pub kind: String,
    /// Invariant name.
    pub name: String,
    /// Target entity type.
    pub entity_type: String,
}

/// Static metadata summary returned by [`CompiledTransition::inspect`].
#[derive(Debug, Clone)]
pub struct TransitionInspection {
    /// Contract IR format version (`"1.0"`).
    pub transition_ir_version: String,
    /// Contract name.
    pub name: String,
    /// Root state record type name.
    pub state_type: String,
    /// Declared persistent identities.
    pub identities: Vec<TransitionIdentity>,
    /// Ordered transition rule names.
    pub transition_names: Vec<String>,
    /// Per-transition summaries.
    pub transitions: IndexMap<String, TransitionRuleSummary>,
    /// Summarized entity invariants.
    pub entity_invariants: Vec<EntityInvariantSummary>,
    /// Global state invariant assertion names.
    pub state_invariants: Vec<String>,
    /// Underlying `state_model` inspection summary.
    pub state_summary: ModelSummary,
}

// ---------------- Compiled Runtime Structures ----------------

enum CompiledEntityInvariantRuntime {
    Immutable {
        spec: TransitionEntityInvariant,
        fields: Vec<String>,
        diag_model: Option<CompiledModel>,
    },
    Monotonic {
        spec: TransitionEntityInvariant,
        field: String,
        model: CompiledModel,
        reflexive: bool,
    },
    Predicate {
        spec: TransitionEntityInvariant,
        model: CompiledModel,
        local_only: bool,
        include_entities: bool,
        include_diff: bool,
        include_before: bool,
        include_after: bool,
    },
}

struct CompiledMutableRuleRuntime {
    keys_model: Option<CompiledModel>,
}

struct CompiledTransitionRuntime {
    def: TransitionRule,
    event_model: Option<CompiledModel>,
    precondition_model: Option<CompiledModel>,
    compute_model: Option<CompiledModel>,
    postcondition_model: Option<CompiledModel>,
    mutable_rules: Vec<CompiledMutableRuleRuntime>,
    include_before_entities_in_pre: bool,
    include_before_entities_in_compute: bool,
    include_entities_in_post: bool,
    include_diff_in_post: bool,
}

struct CompiledStateInvariantRuntime {
    model: CompiledModel,
    include_entities: bool,
    include_diff: bool,
}

type EntityViewMap = HashMap<String, HashMap<String, CoreValue>>;

#[derive(Clone)]
struct ValidatedSnapshot {
    bound_core: CoreValue,
    hash: String,
    index: Rc<SnapshotEntityIndex>,
    scope: &'static str,
    projected_state: Rc<RefCell<Option<CoreValue>>>,
    entities_map: Rc<RefCell<Option<CoreValue>>>,
    view_by_type: Rc<RefCell<Option<Rc<EntityViewMap>>>>,
}

impl ValidatedSnapshot {
    fn new(
        bound_core: CoreValue,
        hash: String,
        index: Rc<SnapshotEntityIndex>,
        scope: &'static str,
    ) -> Self {
        Self {
            bound_core,
            hash,
            index,
            scope,
            projected_state: Rc::new(RefCell::new(None)),
            entities_map: Rc::new(RefCell::new(None)),
            view_by_type: Rc::new(RefCell::new(None)),
        }
    }

    fn projected_state(&self, root_type: &IrType, types: &IndexMap<String, IrType>) -> CoreValue {
        if let Some(hit) = self.projected_state.borrow().as_ref() {
            return hit.clone();
        }
        let proj = build_projected_core_value(
            &self.bound_core,
            Some(root_type),
            types,
            &self.index.by_path,
            self.scope,
            false,
        );
        *self.projected_state.borrow_mut() = Some(proj.clone());
        proj
    }

    fn entities_map(&self, topo_order: &[String], types: &IndexMap<String, IrType>) -> CoreValue {
        if let Some(hit) = self.entities_map.borrow().as_ref() {
            return hit.clone();
        }
        let map = build_entities_map_core_value(&self.index, topo_order, types, self.scope);
        *self.entities_map.borrow_mut() = Some(map.clone());
        map
    }

    fn view_by_type(
        &self,
        topo_order: &[String],
        types: &IndexMap<String, IrType>,
    ) -> Rc<EntityViewMap> {
        if let Some(hit) = self.view_by_type.borrow().as_ref() {
            return hit.clone();
        }
        let ents = self.entities_map(topo_order, types);
        let mut out = HashMap::new();
        if let CoreValue::Object(types_entries) = ents {
            for (t_name, t_val) in types_entries {
                let mut m = HashMap::new();
                if let CoreValue::Object(key_entries) = t_val {
                    for (k, v) in key_entries {
                        m.insert(k, v);
                    }
                }
                out.insert(t_name, m);
            }
        }
        let rc = Rc::new(out);
        *self.view_by_type.borrow_mut() = Some(rc.clone());
        rc
    }
}

struct CompiledTransitionInner {
    envelope: TransitionIrEnvelope,
    state_model: CompiledModel,
    event_model: Option<CompiledModel>,
    state_wrapper_key: String,
    state_strip_root: String,
    state_root_type: IrType,
    state_types: IndexMap<String, IrType>,
    event_wrapper_key: Option<String>,
    event_strip_root: Option<String>,
    event_root_type: Option<IrType>,
    event_types: IndexMap<String, IrType>,
    identities_map: IndexMap<String, EntityIdSpecInternal>,
    topo_order: Vec<String>,
    entity_invariants: Vec<CompiledEntityInvariantRuntime>,
    transitions: IndexMap<String, CompiledTransitionRuntime>,
    state_invariant: Option<CompiledStateInvariantRuntime>,
    diag_names: HashSet<String>,
    validated_cache: RefCell<HashMap<String, ValidatedSnapshot>>,
    local_entity_cache: RefCell<HashMap<String, Vec<TransitionIssue>>>,
}

/// Compiled Stage 3 state-transition contract ready for execution and verification.
#[derive(Clone)]
pub struct CompiledTransition {
    inner: Rc<CompiledTransitionInner>,
}

impl fmt::Debug for CompiledTransition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledTransition")
            .field("name", &self.inner.envelope.name)
            .field("state_type", &self.inner.envelope.state_type)
            .finish()
    }
}

impl CompiledTransition {
    /// Return a canonical clone of the underlying [`TransitionIrEnvelope`].
    pub fn to_ir(&self) -> TransitionIrEnvelope {
        self.inner.envelope.clone()
    }

    /// Serialize the contract's `transition-ir/v1` envelope into canonical JSON.
    pub fn serialize_ir(&self) -> Result<String, String> {
        serialize_transition_ir(&self.inner.envelope)
    }

    /// Return static metadata and dependency inspection summary for this contract.
    pub fn inspect(&self) -> TransitionInspection {
        let mut transitions_out = IndexMap::new();
        for (name, tr) in &self.inner.transitions {
            let mut deps = IndexMap::new();
            if let Some(ref m) = tr.precondition_model {
                deps.insert("precondition".into(), m.dependencies(None));
            }
            if let Some(ref m) = tr.compute_model {
                deps.insert("compute".into(), m.dependencies(None));
            }
            if let Some(ref m) = tr.postcondition_model {
                deps.insert("postcondition".into(), m.dependencies(None));
            }
            transitions_out.insert(
                name.clone(),
                TransitionRuleSummary {
                    kind: tr.def.kind,
                    has_compute: tr.def.kind == TransitionKind::Function,
                    preconditions: assertion_names_from_members(&tr.def.preconditions),
                    postconditions: assertion_names_from_members(&tr.def.postconditions),
                    has_frame: tr.def.frame.is_some(),
                    dependencies: deps,
                },
            );
        }
        TransitionInspection {
            transition_ir_version: self.inner.envelope.transition_ir_version.clone(),
            name: self.inner.envelope.name.clone(),
            state_type: self.inner.envelope.state_type.clone(),
            identities: self.inner.envelope.identities.clone(),
            transition_names: self.inner.transitions.keys().cloned().collect(),
            transitions: transitions_out,
            entity_invariants: self
                .inner
                .envelope
                .entity_invariants
                .iter()
                .map(|ei| EntityInvariantSummary {
                    kind: ei.kind_str().into(),
                    name: ei.name().into(),
                    entity_type: ei.entity_type().into(),
                })
                .collect(),
            state_invariants: assertion_names_from_members(&self.inner.envelope.state_invariants),
            state_summary: self.inner.state_model.inspect().clone(),
        }
    }

    /// Materialize defaults/derived fields of `state` via `state_model`, returning canonical [`CoreValue`].
    pub fn to_canonical_state_core_value(&self, state: impl IntoCoreValue) -> CoreValue {
        let _gc_scope = crate::semantics::lifetime::EngineGuard::new();
        let raw = coerce_core_for_ir_type(
            state.into_core_value(),
            Some(&self.inner.state_root_type),
            &self.inner.state_types,
        );
        let cleaned = prepare_candidate_for_state_model(
            &raw,
            Some(&self.inner.state_root_type),
            &self.inner.state_types,
        );
        let mut inputs = IndexMap::new();
        inputs.insert(self.inner.state_wrapper_key.clone(), cleaned);
        let res = eval_model(
            &self.inner.state_model,
            inputs,
            vec![self.inner.state_wrapper_key.clone()],
        );
        res.outputs_value
            .get(&self.inner.state_wrapper_key)
            .cloned()
            .unwrap_or(raw)
    }

    /// Compute the deterministic lowercase SHA-256 hex digest of a canonical state snapshot.
    pub fn state_hash(&self, state: impl IntoCoreValue) -> Result<String, TransitionError> {
        let core = self.to_canonical_state_core_value(state);
        let json = canonical_core_value_to_json(&core).map_err(|msg| {
            let mut iss = make_issue(
                TransitionPhase::AfterState,
                IrSeverity::Error,
                msg,
                "$",
                "$",
            );
            iss.code = Some("E4001".into());
            TransitionError::new(vec![iss])
        })?;
        Ok(sha256_hex(&json))
    }

    fn bind_and_validate_snapshot(
        &self,
        raw_input: CoreValue,
        phase: TransitionPhase,
        allow_derived_strip: bool,
        incremental: bool,
    ) -> (Option<ValidatedSnapshot>, Vec<TransitionIssue>, bool) {
        let scope = if phase == TransitionPhase::BeforeState {
            "before"
        } else {
            "after"
        };
        let coerced = coerce_core_for_ir_type(
            raw_input,
            Some(&self.inner.state_root_type),
            &self.inner.state_types,
        );
        let bind_input = if allow_derived_strip {
            prepare_candidate_for_state_model(
                &coerced,
                Some(&self.inner.state_root_type),
                &self.inner.state_types,
            )
        } else {
            coerced
        };

        let cache_key = format!(
            "{}:{}:{}",
            phase.as_str(),
            if allow_derived_strip { '1' } else { '0' },
            core_value_to_json(&bind_input).unwrap_or_default()
        );
        if incremental {
            if let Some(cached) = self.inner.validated_cache.borrow().get(&cache_key) {
                if cached.index.duplicates.is_empty() {
                    return (
                        Some(cached.clone()),
                        Vec::new(),
                        self.inner.state_model.inspect().portable,
                    );
                }
            }
        }

        let mut inputs = IndexMap::new();
        inputs.insert(self.inner.state_wrapper_key.clone(), bind_input);
        let res = eval_model(
            &self.inner.state_model,
            inputs,
            vec![self.inner.state_wrapper_key.clone()],
        );
        let mut issues: Vec<TransitionIssue> = res
            .diagnostics
            .iter()
            .map(|d| {
                core_diag_to_phase_issue(
                    d,
                    phase,
                    Some(&self.inner.state_strip_root),
                    Some(scope),
                    None,
                    None,
                )
            })
            .collect();
        let Some(bound_core) = res
            .outputs_value
            .get(&self.inner.state_wrapper_key)
            .cloned()
        else {
            return (None, sort_transition_issues(&issues), res.portable);
        };
        if !res.ok {
            return (None, sort_transition_issues(&issues), res.portable);
        }

        let index = Rc::new(index_snapshot_entities(
            &bound_core,
            &self.inner.state_root_type,
            &self.inner.state_types,
            &self.inner.identities_map,
            &self.inner.topo_order,
            &self.inner.envelope.name,
            phase,
        ));
        issues.extend(index.duplicates.iter().cloned());
        let sorted = sort_transition_issues(&issues);
        let hash = match canonical_core_value_to_json(&bound_core) {
            Ok(j) => sha256_hex(&j),
            Err(_) => String::new(),
        };
        let snap = ValidatedSnapshot::new(bound_core, hash, index, scope);
        if incremental && sorted.is_empty() {
            let mut cache = self.inner.validated_cache.borrow_mut();
            if cache.len() > MAX_CACHE_ENTRIES {
                cache.clear();
            }
            cache.insert(cache_key, snap.clone());
        }
        (Some(snap), sorted, res.portable)
    }

    /// Validate a standalone state snapshot against `state_model` and persistent `identities`.
    pub fn validate_state(
        &self,
        state: impl IntoCoreValue,
        options: Option<&ValidateStateOptions>,
    ) -> ValidateStateResult<CoreValue> {
        let _gc_scope = crate::semantics::lifetime::EngineGuard::new();
        let allow_derived = options
            .and_then(|o| o.allow_derived_fields)
            .unwrap_or(false);
        let (snap_opt, issues, portable) = self.bind_and_validate_snapshot(
            state.into_core_value(),
            TransitionPhase::BeforeState,
            allow_derived,
            false,
        );
        let (sorted, errors, warnings, infos) = slice_issues(issues);
        let Some(snap) = snap_opt else {
            return ValidateStateResult {
                ok: false,
                portable,
                value: None,
                hash: None,
                issues: sorted,
                errors,
                warnings,
                infos,
            };
        };
        if !errors.is_empty() {
            return ValidateStateResult {
                ok: false,
                portable,
                value: None,
                hash: None,
                issues: sorted,
                errors,
                warnings,
                infos,
            };
        }
        ValidateStateResult {
            ok: true,
            portable,
            value: Some(snap.bound_core),
            hash: Some(snap.hash),
            issues: sorted,
            errors,
            warnings,
            infos,
        }
    }

    /// Compute the identity-aware structural diff between `before` and `after`.
    pub fn diff(&self, before: impl IntoCoreValue, after: impl IntoCoreValue) -> StateDiff {
        let _gc_scope = crate::semantics::lifetime::EngineGuard::new();
        let (b_snap, b_issues, _) = self.bind_and_validate_snapshot(
            before.into_core_value(),
            TransitionPhase::BeforeState,
            false,
            false,
        );
        let (a_snap, a_issues, _) = self.bind_and_validate_snapshot(
            after.into_core_value(),
            TransitionPhase::AfterState,
            false,
            false,
        );
        let mut all_issues = b_issues;
        all_issues.extend(a_issues);
        let (Some(bs), Some(asnap)) = (&b_snap, &a_snap) else {
            let bh = bs_hash(&b_snap);
            let ah = bs_hash(&a_snap);
            return StateDiff {
                ok: false,
                stuttering: false,
                has_changes: bh != ah,
                before_hash: bh,
                after_hash: ah,
                by_type: IndexMap::new(),
                changes: Vec::new(),
                issues: sort_transition_issues(&all_issues),
            };
        };
        compute_state_diff_from_indexed(
            &bs.hash,
            &asnap.hash,
            &bs.index,
            &asnap.index,
            &self.inner.topo_order,
            &self.inner.state_types,
            all_issues,
        )
    }

    fn resolve_transition_and_event<'a>(
        &'a self,
        event: CoreValue,
        transition_name: Option<&str>,
    ) -> (
        Option<&'a CompiledTransitionRuntime>,
        Option<CoreValue>,
        Vec<TransitionIssue>,
    ) {
        let mut issues = Vec::new();
        let mut base_event_core: Option<CoreValue> = None;

        if let (Some(ref ev_model), Some(ref ev_wkey), Some(ref ev_root_ty)) = (
            &self.inner.event_model,
            &self.inner.event_wrapper_key,
            &self.inner.event_root_type,
        ) {
            let ev_raw =
                coerce_core_for_ir_type(event.clone(), Some(ev_root_ty), &self.inner.event_types);
            let mut inputs = IndexMap::new();
            inputs.insert(ev_wkey.clone(), ev_raw);
            let ev_res = eval_model(ev_model, inputs, vec![ev_wkey.clone()]);
            for d in &ev_res.diagnostics {
                issues.push(core_diag_to_phase_issue(
                    d,
                    TransitionPhase::Event,
                    self.inner.event_strip_root.as_deref(),
                    Some("event"),
                    None,
                    None,
                ));
            }
            let Some(bound) = ev_res.outputs_value.get(ev_wkey).cloned() else {
                return (None, None, sort_transition_issues(&issues));
            };
            if !ev_res.ok {
                return (None, None, sort_transition_issues(&issues));
            }
            base_event_core = Some(bound);
        }

        let matches_tag = |tr: &CompiledTransitionRuntime, ev_core: Option<&CoreValue>| -> bool {
            let (Some(ref tf), Some(ref tv)) = (&tr.def.tag_field, &tr.def.tag_value) else {
                return true;
            };
            let Some(CoreValue::Object(entries)) = ev_core else {
                return false;
            };
            let Some((_, f)) = entries.iter().find(|(k, _)| k == tf) else {
                return false;
            };
            scalar_matches_core_value(tv, f)
        };

        let bind_transition_event = |tr: &CompiledTransitionRuntime,
                                     ev_input: Option<&CoreValue>|
         -> Result<CoreValue, Vec<TransitionIssue>> {
            let check_ev = ev_input.or(base_event_core.as_ref());
            if !matches_tag(tr, check_ev) {
                let tf = tr.def.tag_field.as_deref().unwrap_or("");
                let mut iss = make_issue(
                    TransitionPhase::Event,
                    IrSeverity::Error,
                    format!(
                        "event tag field '{tf}' did not match transition '{}'",
                        tr.def.name
                    ),
                    format!("event.{tf}"),
                    format!("$.{tf}"),
                );
                iss.code = Some("E4001".into());
                iss.event_path = Some(format!("$.{tf}"));
                return Err(vec![iss]);
            }
            if let (Some(ref arm_model), Some(ref et)) = (&tr.event_model, &tr.def.event_type) {
                let raw_arm = match ev_input.or(base_event_core.as_ref()) {
                    Some(v) => v.clone(),
                    None => {
                        coerce_core_for_ir_type(event.clone(), Some(et), &self.inner.event_types)
                    }
                };
                let mut inputs = IndexMap::new();
                inputs.insert("__event".into(), raw_arm);
                let arm_res = eval_model(arm_model, inputs, vec!["__event".into()]);
                let errs: Vec<TransitionIssue> = arm_res
                    .diagnostics
                    .iter()
                    .map(|d| {
                        core_diag_to_phase_issue(
                            d,
                            TransitionPhase::Event,
                            Some("__event"),
                            Some("event"),
                            None,
                            None,
                        )
                    })
                    .collect();
                if !arm_res.ok {
                    return Err(errs);
                }
                let Some(bound) = arm_res.outputs_value.get("__event").cloned() else {
                    return Err(errs);
                };
                return Ok(bound);
            }
            let fallback = match ev_input.or(base_event_core.as_ref()) {
                Some(v) => v.clone(),
                None => event.clone(),
            };
            Ok(fallback)
        };

        if let Some(t_name) = transition_name {
            let Some(tr) = self.inner.transitions.get(t_name) else {
                let mut iss = make_issue(
                    TransitionPhase::Event,
                    IrSeverity::Error,
                    format!("unknown transition '{t_name}'"),
                    "event",
                    "$",
                );
                iss.code = Some("E4001".into());
                issues.push(iss);
                return (None, None, sort_transition_issues(&issues));
            };
            match bind_transition_event(tr, base_event_core.as_ref()) {
                Ok(bound) => return (Some(tr), Some(bound), sort_transition_issues(&issues)),
                Err(errs) => {
                    issues.extend(errs);
                    return (None, None, sort_transition_issues(&issues));
                }
            }
        }

        if self.inner.transitions.is_empty() {
            let mut iss = make_issue(
                TransitionPhase::Event,
                IrSeverity::Error,
                "no transitions defined in contract",
                "event",
                "$",
            );
            iss.code = Some("E4001".into());
            issues.push(iss);
            return (None, None, sort_transition_issues(&issues));
        }

        let raw_ev_fallback = base_event_core.as_ref().unwrap_or(&event);
        let mut matches = Vec::new();
        for tr in self.inner.transitions.values() {
            if self.inner.transitions.len() > 1
                && tr.def.tag_field.is_none()
                && tr.def.event_type.is_none()
            {
                continue;
            }
            if let Ok(bound) = bind_transition_event(tr, Some(raw_ev_fallback)) {
                matches.push((tr, bound));
            }
        }

        if matches.len() == 1 {
            let (tr, bound) = matches.into_iter().next().expect("checked");
            return (Some(tr), Some(bound), sort_transition_issues(&issues));
        }

        let msg = if matches.is_empty() {
            "event did not match any transition".to_string()
        } else {
            let names: Vec<&str> = matches.iter().map(|(t, _)| t.def.name.as_str()).collect();
            format!(
                "event ambiguously matched transitions: {}",
                names.join(", ")
            )
        };
        let mut iss = make_issue(TransitionPhase::Event, IrSeverity::Error, msg, "event", "$");
        iss.code = Some("E4001".into());
        iss.event_path = Some("$".into());
        issues.push(iss);
        (None, None, sort_transition_issues(&issues))
    }

    fn eval_frame_policy(
        &self,
        tr: &CompiledTransitionRuntime,
        before_snap: &ValidatedSnapshot,
        bound_event: Option<&CoreValue>,
        diff: &StateDiff,
    ) -> Vec<TransitionIssue> {
        let Some(ref frame) = tr.def.frame else {
            return Vec::new();
        };
        let mut issues = Vec::new();
        let rule_id = format!("{}.{}.__frame", self.inner.envelope.name, tr.def.name);

        let mut allowed_all_fields_types: HashSet<&str> = HashSet::new();
        let mut allowed_whole_fields_by_type: HashMap<&str, HashSet<&str>> = HashMap::new();
        let mut allowed_key_all_fields: HashMap<&str, HashSet<String>> = HashMap::new();
        let mut allowed_key_specific_fields: HashMap<&str, HashMap<String, HashSet<&str>>> =
            HashMap::new();

        if let Some(ref mut_ents) = frame.mutable_entities {
            for (i, rule) in mut_ents.iter().enumerate() {
                let runtime_rule = &tr.mutable_rules[i];
                if rule.keys_expr.is_none() {
                    match &rule.fields {
                        None => {
                            allowed_all_fields_types.insert(rule.entity_type.as_str());
                        }
                        Some(fs) => {
                            let set = allowed_whole_fields_by_type
                                .entry(rule.entity_type.as_str())
                                .or_default();
                            for f in fs {
                                set.insert(f.as_str());
                            }
                        }
                    }
                    continue;
                }
                let Some(ref keys_model) = runtime_rule.keys_model else {
                    continue;
                };
                let mut inputs = IndexMap::new();
                inputs.insert("before".into(), before_snap.bound_core.clone());
                if let Some(ev) = bound_event {
                    inputs.insert("event".into(), ev.clone());
                }
                inputs.insert(
                    "before_entities".into(),
                    before_snap.entities_map(&self.inner.topo_order, &self.inner.state_types),
                );
                let key_res = eval_model(keys_model, inputs, vec!["__keys".into()]);
                for d in &key_res.diagnostics {
                    issues.push(core_diag_to_phase_issue(
                        d,
                        TransitionPhase::Frame,
                        Some("__keys"),
                        Some("before"),
                        Some(rule_id.clone()),
                        None,
                    ));
                }
                let mut keys_list = Vec::new();
                match key_res.outputs_value.get("__keys") {
                    Some(CoreValue::Str(s)) => keys_list.push(s.clone()),
                    Some(CoreValue::Array(items)) => {
                        for it in items {
                            if let CoreValue::Str(s) = it {
                                keys_list.push(s.clone());
                            }
                        }
                    }
                    _ => {}
                }
                for k in keys_list {
                    match &rule.fields {
                        None => {
                            allowed_key_all_fields
                                .entry(rule.entity_type.as_str())
                                .or_default()
                                .insert(k);
                        }
                        Some(fs) => {
                            let by_key = allowed_key_specific_fields
                                .entry(rule.entity_type.as_str())
                                .or_default();
                            let fset = by_key.entry(k).or_default();
                            for f in fs {
                                fset.insert(f.as_str());
                            }
                        }
                    }
                }
            }
        }

        let allow_add: HashSet<&str> = frame
            .allow_add
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(String::as_str)
            .collect();
        let forbid_add: HashSet<&str> = frame
            .forbid_add
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(String::as_str)
            .collect();
        let allow_remove: HashSet<&str> = frame
            .allow_remove
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(String::as_str)
            .collect();
        let forbid_remove: HashSet<&str> = frame
            .forbid_remove
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(String::as_str)
            .collect();

        for t_name in &self.inner.topo_order {
            let Some(grp) = diff.by_type.get(t_name) else {
                continue;
            };
            let t_str = t_name.as_str();
            let can_add = !forbid_add.contains(t_str)
                && (frame.default_policy == FrameDefaultPolicy::AllowAll
                    || allow_add.contains(t_str));
            if !can_add {
                for item in &grp.added {
                    let after_p = item.after_path.as_deref().unwrap_or("$");
                    let mut iss = make_issue(
                        TransitionPhase::Frame,
                        IrSeverity::Error,
                        format!(
                            "frame policy forbids adding '{}' key {} in '{}'",
                            t_str,
                            json_str(&item.key),
                            tr.def.name
                        ),
                        scope_path_from_decl_path(Some("after"), after_p),
                        after_p,
                    );
                    iss.code = Some("E6001".into());
                    iss.id = Some(rule_id.clone());
                    iss.after_path = Some(after_p.to_string());
                    iss.entity = Some(EntityIssueRef {
                        entity_type: t_name.clone(),
                        key: item.key.clone(),
                    });
                    issues.push(iss);
                }
            }

            let can_remove = !forbid_remove.contains(t_str)
                && (frame.default_policy == FrameDefaultPolicy::AllowAll
                    || allow_remove.contains(t_str));
            if !can_remove {
                for item in &grp.removed {
                    let before_p = item.before_path.as_deref().unwrap_or("$");
                    let mut iss = make_issue(
                        TransitionPhase::Frame,
                        IrSeverity::Error,
                        format!(
                            "frame policy forbids removing '{}' key {} in '{}'",
                            t_str,
                            json_str(&item.key),
                            tr.def.name
                        ),
                        scope_path_from_decl_path(Some("before"), before_p),
                        before_p,
                    );
                    iss.code = Some("E6001".into());
                    iss.id = Some(rule_id.clone());
                    iss.before_path = Some(before_p.to_string());
                    iss.entity = Some(EntityIssueRef {
                        entity_type: t_name.clone(),
                        key: item.key.clone(),
                    });
                    issues.push(iss);
                }
            }

            if frame.default_policy == FrameDefaultPolicy::PreserveUnmentioned {
                for item in &grp.modified {
                    if allowed_all_fields_types.contains(t_str)
                        || allowed_key_all_fields
                            .get(t_str)
                            .is_some_and(|ks| ks.contains(&item.key))
                    {
                        continue;
                    }
                    let type_fields = allowed_whole_fields_by_type.get(t_str);
                    let key_fields = allowed_key_specific_fields
                        .get(t_str)
                        .and_then(|m| m.get(&item.key));
                    for f in &item.modified_fields {
                        if type_fields.is_some_and(|fs| fs.contains(f.as_str()))
                            || key_fields.is_some_and(|fs| fs.contains(f.as_str()))
                        {
                            continue;
                        }
                        let after_base = item.after_path.as_deref().unwrap_or("$");
                        let before_base = item.before_path.as_deref().unwrap_or("$");
                        let after_field = format_path_member(after_base, f);
                        let before_field = format_path_member(before_base, f);
                        let mut iss = make_issue(
                            TransitionPhase::Frame,
                            IrSeverity::Error,
                            format!(
                                "frame policy forbids modifying '{}' key {} field '{f}' in '{}'",
                                t_str,
                                json_str(&item.key),
                                tr.def.name
                            ),
                            scope_path_from_decl_path(Some("after"), &after_field),
                            &after_field,
                        );
                        iss.code = Some("E6001".into());
                        iss.id = Some(rule_id.clone());
                        iss.before_path = Some(before_field);
                        iss.after_path = Some(after_field);
                        iss.entity = Some(EntityIssueRef {
                            entity_type: t_name.clone(),
                            key: item.key.clone(),
                        });
                        issues.push(iss);
                    }
                }
            }
        }

        issues
    }

    fn eval_entity_invariants(
        &self,
        before_snap: &ValidatedSnapshot,
        after_snap: &ValidatedSnapshot,
        diff: &StateDiff,
        diff_core: &mut Option<CoreValue>,
        incremental: bool,
    ) -> Vec<TransitionIssue> {
        if self.inner.entity_invariants.is_empty() {
            return Vec::new();
        }
        let mut issues = Vec::new();

        for (idx, ei) in self.inner.entity_invariants.iter().enumerate() {
            match ei {
                CompiledEntityInvariantRuntime::Immutable {
                    spec,
                    fields,
                    diag_model,
                } => {
                    let t_name = spec.entity_type();
                    let Some(b_idx) = before_snap.index.by_type.get(t_name) else {
                        continue;
                    };
                    let Some(a_idx) = after_snap.index.by_type.get(t_name) else {
                        continue;
                    };
                    let grp = diff.by_type.get(t_name);
                    let mut mod_by_key: HashMap<&str, &EntityDiffItem> = HashMap::new();
                    if let Some(g) = grp {
                        for it in g
                            .modified
                            .iter()
                            .chain(g.moved.iter())
                            .chain(g.unchanged.iter())
                        {
                            mod_by_key.entry(it.key.as_str()).or_insert(it);
                        }
                    }
                    let mut matched_keys: Vec<&str> = a_idx
                        .keys()
                        .filter(|k| b_idx.contains_key(*k))
                        .map(String::as_str)
                        .collect();
                    matched_keys.sort_unstable();
                    let rule_id =
                        format!("{}.{}.{}", self.inner.envelope.name, t_name, spec.name());

                    for key in matched_keys {
                        let item = mod_by_key.get(key).copied();
                        if incremental && item.is_some_and(|it| !it.modified) {
                            continue;
                        }
                        let b_ent = &b_idx[key];
                        let a_ent = &a_idx[key];
                        let mod_fields: HashSet<&str> = item
                            .map(|it| it.modified_fields.iter().map(String::as_str).collect())
                            .unwrap_or_default();
                        for f in fields {
                            if !mod_fields.contains(f.as_str()) {
                                continue;
                            }
                            let b_field = format_path_member(&b_ent.path, f);
                            let a_field = format_path_member(&a_ent.path, f);
                            let mut sev = spec.severity().unwrap_or(IrSeverity::Error);
                            let mut msg = format!(
                                "immutable field '{t_name}.{f}' changed for key {}",
                                json_str(key)
                            );
                            let mut id_out = rule_id.clone();
                            if let Some(dm) = diag_model {
                                let b_view_by_type = before_snap
                                    .view_by_type(&self.inner.topo_order, &self.inner.state_types);
                                let a_view_by_type = after_snap
                                    .view_by_type(&self.inner.topo_order, &self.inner.state_types);
                                let mut inputs = IndexMap::new();
                                inputs.insert("before".into(), before_snap.bound_core.clone());
                                inputs.insert("after".into(), after_snap.bound_core.clone());
                                if let Some(bv) =
                                    b_view_by_type.get(t_name).and_then(|m| m.get(key))
                                {
                                    inputs.insert("before_entity".into(), bv.clone());
                                }
                                if let Some(av) =
                                    a_view_by_type.get(t_name).and_then(|m| m.get(key))
                                {
                                    inputs.insert("after_entity".into(), av.clone());
                                }
                                inputs.insert("entity_key".into(), CoreValue::Str(key.into()));
                                let dres = eval_model(dm, inputs, vec!["__result".into()]);
                                if let Some(d) = dres.diagnostics.first() {
                                    sev = d.severity;
                                    msg = d.message.clone();
                                    id_out = normalize_assert_diag_id(
                                        d,
                                        &format!("{}.{t_name}", self.inner.envelope.name),
                                        &self.inner.diag_names,
                                    )
                                    .unwrap_or_else(|| rule_id.clone());
                                }
                            }
                            let mut iss = make_issue(
                                TransitionPhase::EntityInvariant,
                                sev,
                                msg,
                                scope_path_from_decl_path(Some("after"), &a_field),
                                &a_field,
                            );
                            iss.code = Some(match sev {
                                IrSeverity::Error => "E6001".into(),
                                IrSeverity::Warn => "W6001".into(),
                                IrSeverity::Info => "I6001".into(),
                            });
                            iss.id = Some(id_out);
                            iss.before_path = Some(b_field);
                            iss.after_path = Some(a_field);
                            iss.entity = Some(EntityIssueRef {
                                entity_type: t_name.to_string(),
                                key: key.to_string(),
                            });
                            issues.push(iss);
                        }
                    }
                }
                CompiledEntityInvariantRuntime::Monotonic {
                    spec,
                    field,
                    model,
                    reflexive,
                } => {
                    let t_name = spec.entity_type();
                    let Some(b_idx) = before_snap.index.by_type.get(t_name) else {
                        continue;
                    };
                    let Some(a_idx) = after_snap.index.by_type.get(t_name) else {
                        continue;
                    };
                    let grp = diff.by_type.get(t_name);
                    let mut mod_by_key: HashMap<&str, &EntityDiffItem> = HashMap::new();
                    if let Some(g) = grp {
                        for it in g
                            .modified
                            .iter()
                            .chain(g.moved.iter())
                            .chain(g.unchanged.iter())
                        {
                            mod_by_key.entry(it.key.as_str()).or_insert(it);
                        }
                    }
                    let mut matched_keys: Vec<&str> = a_idx
                        .keys()
                        .filter(|k| b_idx.contains_key(*k))
                        .map(String::as_str)
                        .collect();
                    matched_keys.sort_unstable();
                    let rule_id =
                        format!("{}.{}.{}", self.inner.envelope.name, t_name, spec.name());

                    for key in matched_keys {
                        let item = mod_by_key.get(key).copied();
                        if incremental && *reflexive && item.is_some_and(|it| !it.modified) {
                            continue;
                        }
                        let b_view_by_type = before_snap
                            .view_by_type(&self.inner.topo_order, &self.inner.state_types);
                        let a_view_by_type = after_snap
                            .view_by_type(&self.inner.topo_order, &self.inner.state_types);
                        let Some(b_view) = b_view_by_type.get(t_name).and_then(|m| m.get(key))
                        else {
                            continue;
                        };
                        let Some(a_view) = a_view_by_type.get(t_name).and_then(|m| m.get(key))
                        else {
                            continue;
                        };
                        let b_ent = &b_idx[key];
                        let a_ent = &a_idx[key];
                        let mut inputs = IndexMap::new();
                        inputs.insert("before_entity".into(), b_view.clone());
                        inputs.insert("after_entity".into(), a_view.clone());
                        inputs.insert("entity_key".into(), CoreValue::Str(key.into()));
                        let eres = eval_model(model, inputs, vec!["__result".into()]);
                        let b_field = format_path_member(&b_ent.path, field);
                        let a_field = format_path_member(&a_ent.path, field);
                        for d in &eres.diagnostics {
                            let sev = spec.severity().unwrap_or(d.severity);
                            let code = match d.code.as_deref() {
                                Some("E6001" | "W6001" | "I6001") | None => match sev {
                                    IrSeverity::Error => Some("E6001".into()),
                                    IrSeverity::Warn => Some("W6001".into()),
                                    IrSeverity::Info => Some("I6001".into()),
                                },
                                Some(c) => Some(c.to_string()),
                            };
                            let mut iss = make_issue(
                                TransitionPhase::EntityInvariant,
                                sev,
                                d.message.clone(),
                                scope_path_from_decl_path(Some("after"), &a_field),
                                &a_field,
                            );
                            iss.code = code;
                            iss.id = Some(
                                normalize_assert_diag_id(
                                    d,
                                    &format!("{}.{t_name}", self.inner.envelope.name),
                                    &self.inner.diag_names,
                                )
                                .unwrap_or_else(|| rule_id.clone()),
                            );
                            iss.before_path = Some(b_field.clone());
                            iss.after_path = Some(a_field.clone());
                            iss.entity = Some(EntityIssueRef {
                                entity_type: t_name.to_string(),
                                key: key.to_string(),
                            });
                            issues.push(iss);
                        }
                    }
                }
                CompiledEntityInvariantRuntime::Predicate {
                    spec,
                    model,
                    local_only,
                    include_entities,
                    include_diff,
                    include_before,
                    include_after,
                } => {
                    let t_name = spec.entity_type();
                    let b_idx = before_snap.index.by_type.get(t_name);
                    let a_idx = after_snap.index.by_type.get(t_name);
                    let grp = diff.by_type.get(t_name);
                    let mut diff_by_key: HashMap<&str, &EntityDiffItem> = HashMap::new();
                    if let Some(g) = grp {
                        for it in g
                            .added
                            .iter()
                            .chain(g.removed.iter())
                            .chain(g.moved.iter())
                            .chain(g.modified.iter())
                            .chain(g.unchanged.iter())
                        {
                            diff_by_key.entry(it.key.as_str()).or_insert(it);
                        }
                    }
                    let mut keys: Vec<String> = match spec {
                        TransitionEntityInvariant::OnMatched { .. } => a_idx
                            .map(|am| {
                                am.keys()
                                    .filter(|k| b_idx.is_some_and(|bm| bm.contains_key(*k)))
                                    .cloned()
                                    .collect()
                            })
                            .unwrap_or_default(),
                        TransitionEntityInvariant::OnAdded { .. } => a_idx
                            .map(|am| {
                                am.keys()
                                    .filter(|k| !b_idx.is_some_and(|bm| bm.contains_key(*k)))
                                    .cloned()
                                    .collect()
                            })
                            .unwrap_or_default(),
                        TransitionEntityInvariant::OnRemoved { .. } => b_idx
                            .map(|bm| {
                                bm.keys()
                                    .filter(|k| !a_idx.is_some_and(|am| am.contains_key(*k)))
                                    .cloned()
                                    .collect()
                            })
                            .unwrap_or_default(),
                        _ => Vec::new(),
                    };
                    if keys.is_empty() {
                        continue;
                    }
                    keys.sort();
                    let fallback_id =
                        format!("{}.{t_name}.{}", self.inner.envelope.name, spec.name());
                    let b_view_by_type =
                        before_snap.view_by_type(&self.inner.topo_order, &self.inner.state_types);
                    let a_view_by_type =
                        after_snap.view_by_type(&self.inner.topo_order, &self.inner.state_types);
                    let before_proj = include_before.then(|| {
                        before_snap
                            .projected_state(&self.inner.state_root_type, &self.inner.state_types)
                    });
                    let after_proj = include_after.then(|| {
                        after_snap
                            .projected_state(&self.inner.state_root_type, &self.inner.state_types)
                    });
                    let (before_entities_val, after_entities_val) = if *include_entities {
                        (
                            Some(
                                before_snap
                                    .entities_map(&self.inner.topo_order, &self.inner.state_types),
                            ),
                            Some(
                                after_snap
                                    .entities_map(&self.inner.topo_order, &self.inner.state_types),
                            ),
                        )
                    } else {
                        (None, None)
                    };
                    let diff_val = if *include_diff {
                        Some(
                            diff_core
                                .get_or_insert_with(|| {
                                    diff_to_core_value(diff, &self.inner.topo_order)
                                })
                                .clone(),
                        )
                    } else {
                        None
                    };

                    for key in keys {
                        let b_ent = b_idx.and_then(|m| m.get(&key));
                        let a_ent = a_idx.and_then(|m| m.get(&key));
                        let b_view = b_view_by_type.get(t_name).and_then(|m| m.get(&key));
                        let a_view = a_view_by_type.get(t_name).and_then(|m| m.get(&key));
                        let item = diff_by_key.get(key.as_str()).copied();
                        let decl_path = a_ent
                            .map(|e| e.path.as_str())
                            .or_else(|| b_ent.map(|e| e.path.as_str()))
                            .unwrap_or("$");
                        let scope_path = if let Some(ae) = a_ent {
                            scope_path_from_decl_path(Some("after"), &ae.path)
                        } else if let Some(be) = b_ent {
                            scope_path_from_decl_path(Some("before"), &be.path)
                        } else {
                            decl_path.to_string()
                        };

                        let cache_key = if incremental && *local_only {
                            let mod_json: Vec<String> = item
                                .map(|it| it.modified_fields.iter().map(|s| json_str(s)).collect())
                                .unwrap_or_default();
                            Some(format!(
                                "{idx}\0{key}\0{}\0{}\0{}\0[{}]",
                                b_view
                                    .and_then(|v| core_value_to_json(v).ok())
                                    .unwrap_or_default(),
                                a_view
                                    .and_then(|v| core_value_to_json(v).ok())
                                    .unwrap_or_default(),
                                if item.is_some_and(|it| it.moved) {
                                    "1"
                                } else {
                                    "0"
                                },
                                mod_json.join(",")
                            ))
                        } else {
                            None
                        };

                        if let Some(ref ck) = cache_key {
                            if let Some(cached) = self.inner.local_entity_cache.borrow().get(ck) {
                                for c in cached {
                                    let mut cloned = c.clone();
                                    cloned.path = scope_path.clone();
                                    cloned.decl_path = decl_path.to_string();
                                    cloned.before_path = b_ent.map(|e| e.path.clone());
                                    cloned.after_path = a_ent.map(|e| e.path.clone());
                                    cloned.entity = Some(EntityIssueRef {
                                        entity_type: t_name.to_string(),
                                        key: key.clone(),
                                    });
                                    issues.push(cloned);
                                }
                                continue;
                            }
                        }

                        let mut inputs = IndexMap::new();
                        let ty_meta = self.inner.state_types.get(t_name);
                        if let Some(ref proj) = before_proj {
                            inputs.insert("before".into(), proj.clone());
                        }
                        if let Some(ref proj) = after_proj {
                            inputs.insert("after".into(), proj.clone());
                        }
                        if !matches!(spec, TransitionEntityInvariant::OnAdded { .. }) {
                            if let Some(bv) = b_view {
                                inputs.insert("before_entity".into(), bv.clone());
                            } else if let Some(be) = b_ent {
                                inputs.insert(
                                    "before_entity".into(),
                                    build_projected_core_value(
                                        &be.raw_value,
                                        ty_meta,
                                        &self.inner.state_types,
                                        &before_snap.index.by_path,
                                        "before",
                                        true,
                                    ),
                                );
                            }
                        }
                        if !matches!(spec, TransitionEntityInvariant::OnRemoved { .. }) {
                            if let Some(av) = a_view {
                                inputs.insert("after_entity".into(), av.clone());
                            } else if let Some(ae) = a_ent {
                                inputs.insert(
                                    "after_entity".into(),
                                    build_projected_core_value(
                                        &ae.raw_value,
                                        ty_meta,
                                        &self.inner.state_types,
                                        &after_snap.index.by_path,
                                        "after",
                                        true,
                                    ),
                                );
                            }
                        }
                        inputs.insert("entity_key".into(), CoreValue::Str(key.clone()));
                        if matches!(spec, TransitionEntityInvariant::OnMatched { .. }) {
                            if let Some(it) = item {
                                inputs.insert("moved".into(), CoreValue::Bool(it.moved));
                                inputs.insert(
                                    "modified_fields".into(),
                                    CoreValue::Array(
                                        it.modified_fields
                                            .iter()
                                            .map(|f| CoreValue::Str(f.clone()))
                                            .collect(),
                                    ),
                                );
                            }
                        }
                        if let (Some(be), Some(ae)) = (&before_entities_val, &after_entities_val) {
                            inputs.insert("before_entities".into(), be.clone());
                            inputs.insert("after_entities".into(), ae.clone());
                        }
                        if let Some(ref dc) = diff_val {
                            inputs.insert("diff".into(), dc.clone());
                        }

                        let eres = eval_model(model, inputs, vec!["__result".into()]);
                        let mut rel_issues = Vec::new();
                        for d in &eres.diagnostics {
                            let sev = spec.severity().unwrap_or(d.severity);
                            let code = match d.code.as_deref() {
                                Some("E6001" | "W6001" | "I6001") | None => match sev {
                                    IrSeverity::Error => Some("E6001".into()),
                                    IrSeverity::Warn => Some("W6001".into()),
                                    IrSeverity::Info => Some("I6001".into()),
                                },
                                Some(c) => Some(c.to_string()),
                            };
                            let mut iss = make_issue(
                                TransitionPhase::EntityInvariant,
                                sev,
                                d.message.clone(),
                                &scope_path,
                                decl_path,
                            );
                            iss.code = code;
                            iss.id = Some(
                                normalize_assert_diag_id(
                                    d,
                                    &format!("{}.{t_name}", self.inner.envelope.name),
                                    &self.inner.diag_names,
                                )
                                .unwrap_or_else(|| fallback_id.clone()),
                            );
                            iss.before_path = b_ent.map(|e| e.path.clone());
                            iss.after_path = a_ent.map(|e| e.path.clone());
                            iss.entity = Some(EntityIssueRef {
                                entity_type: t_name.to_string(),
                                key: key.clone(),
                            });
                            rel_issues.push(iss);
                        }
                        if let Some(ck) = cache_key {
                            let mut cache = self.inner.local_entity_cache.borrow_mut();
                            if cache.len() > MAX_CACHE_ENTRIES {
                                cache.clear();
                            }
                            cache.insert(ck, rel_issues.clone());
                        }
                        issues.extend(rel_issues);
                    }
                }
            }
        }

        issues
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_post_and_state_invariants(
        &self,
        before_snap: &ValidatedSnapshot,
        after_snap: &ValidatedSnapshot,
        diff: &StateDiff,
        diff_core: &mut Option<CoreValue>,
        tr: Option<&CompiledTransitionRuntime>,
        bound_event: Option<&CoreValue>,
        run_postconditions: bool,
    ) -> Vec<TransitionIssue> {
        let mut issues = Vec::new();

        if run_postconditions {
            if let Some(tr_rt) = tr {
                if let Some(ref post_model) = tr_rt.postcondition_model {
                    let mut inputs = IndexMap::new();
                    inputs.insert(
                        "before".into(),
                        before_snap
                            .projected_state(&self.inner.state_root_type, &self.inner.state_types),
                    );
                    inputs.insert(
                        "after".into(),
                        after_snap
                            .projected_state(&self.inner.state_root_type, &self.inner.state_types),
                    );
                    if let Some(ev) = bound_event {
                        inputs.insert("event".into(), ev.clone());
                    }
                    if tr_rt.include_entities_in_post {
                        inputs.insert(
                            "before_entities".into(),
                            before_snap
                                .entities_map(&self.inner.topo_order, &self.inner.state_types),
                        );
                        inputs.insert(
                            "after_entities".into(),
                            after_snap
                                .entities_map(&self.inner.topo_order, &self.inner.state_types),
                        );
                    }
                    if tr_rt.include_diff_in_post {
                        let dc = diff_core
                            .get_or_insert_with(|| diff_to_core_value(diff, &self.inner.topo_order))
                            .clone();
                        inputs.insert("diff".into(), dc);
                    }
                    let res = eval_model(post_model, inputs, vec!["__result".into()]);
                    let scope_prefix = format!("{}.{}", self.inner.envelope.name, tr_rt.def.name);
                    for d in &res.diagnostics {
                        let id_ov =
                            normalize_assert_diag_id(d, &scope_prefix, &self.inner.diag_names);
                        issues.push(core_diag_to_phase_issue(
                            d,
                            TransitionPhase::Postcondition,
                            Some("__result"),
                            Some("after"),
                            id_ov,
                            None,
                        ));
                    }
                }
            }
        }

        if let Some(ref si) = self.inner.state_invariant {
            let mut inputs = IndexMap::new();
            inputs.insert(
                "before".into(),
                before_snap.projected_state(&self.inner.state_root_type, &self.inner.state_types),
            );
            inputs.insert(
                "after".into(),
                after_snap.projected_state(&self.inner.state_root_type, &self.inner.state_types),
            );
            if si.include_entities {
                inputs.insert(
                    "before_entities".into(),
                    before_snap.entities_map(&self.inner.topo_order, &self.inner.state_types),
                );
                inputs.insert(
                    "after_entities".into(),
                    after_snap.entities_map(&self.inner.topo_order, &self.inner.state_types),
                );
            }
            if si.include_diff {
                let dc = diff_core
                    .get_or_insert_with(|| diff_to_core_value(diff, &self.inner.topo_order))
                    .clone();
                inputs.insert("diff".into(), dc);
            }
            let res = eval_model(&si.model, inputs, vec!["__result".into()]);
            for d in &res.diagnostics {
                let id_ov =
                    normalize_assert_diag_id(d, &self.inner.envelope.name, &self.inner.diag_names);
                issues.push(core_diag_to_phase_issue(
                    d,
                    TransitionPhase::StateInvariant,
                    Some("__result"),
                    Some("after"),
                    id_ov,
                    None,
                ));
            }
        }

        issues
    }

    /// Check cross-snapshot entity invariants and global state invariants without event rules.
    pub fn check_invariants(
        &self,
        before: impl IntoCoreValue,
        after: impl IntoCoreValue,
        options: Option<&CheckInvariantsOptions>,
    ) -> TransitionResult<CoreValue> {
        let _gc_scope = crate::semantics::lifetime::EngineGuard::new();
        let incremental = options.and_then(|o| o.incremental).unwrap_or(true);
        let (b_snap, b_issues, portable_b) = self.bind_and_validate_snapshot(
            before.into_core_value(),
            TransitionPhase::BeforeState,
            false,
            incremental,
        );
        let (a_snap, a_issues, portable_a) = self.bind_and_validate_snapshot(
            after.into_core_value(),
            TransitionPhase::AfterState,
            false,
            incremental,
        );
        let mut early = b_issues;
        early.extend(a_issues);
        if b_snap.is_none() || a_snap.is_none() || has_error_issues(&early) {
            let (issues, errors, warnings, infos) = slice_issues(early);
            return TransitionResult {
                ok: false,
                portable: portable_b && portable_a,
                transition: None,
                before_hash: None,
                after_hash: None,
                stuttering: None,
                before_state: None,
                after_state: None,
                diff: None,
                issues,
                errors,
                warnings,
                infos,
            };
        }
        let bs = b_snap.expect("checked");
        let asnap = a_snap.expect("checked");
        let diff = compute_state_diff_from_indexed(
            &bs.hash,
            &asnap.hash,
            &bs.index,
            &asnap.index,
            &self.inner.topo_order,
            &self.inner.state_types,
            Vec::new(),
        );
        let mut diff_core = None;

        let mut all_issues = early;
        all_issues.extend(self.eval_entity_invariants(
            &bs,
            &asnap,
            &diff,
            &mut diff_core,
            incremental,
        ));
        all_issues.extend(self.eval_post_and_state_invariants(
            &bs,
            &asnap,
            &diff,
            &mut diff_core,
            None,
            None,
            false,
        ));

        let (issues, errors, warnings, infos) = slice_issues(all_issues);
        let ok = errors.is_empty();
        TransitionResult {
            ok,
            portable: portable_b && portable_a,
            transition: None,
            before_hash: Some(bs.hash),
            after_hash: Some(asnap.hash),
            stuttering: Some(diff.stuttering),
            before_state: Some(bs.bound_core),
            after_state: if ok { Some(asnap.bound_core) } else { None },
            diff: Some(diff),
            issues,
            errors,
            warnings,
            infos,
        }
    }

    fn run_precondition_and_compute(
        &self,
        b_snap: &ValidatedSnapshot,
        tr: &CompiledTransitionRuntime,
        bound_event: Option<&CoreValue>,
        incremental: bool,
    ) -> (bool, Option<ValidatedSnapshot>, Vec<TransitionIssue>, bool) {
        let mut issues = Vec::new();
        let mut portable = true;

        if let Some(ref pre_model) = tr.precondition_model {
            let mut inputs = IndexMap::new();
            inputs.insert(
                "before".into(),
                b_snap.projected_state(&self.inner.state_root_type, &self.inner.state_types),
            );
            if let Some(ev) = bound_event {
                inputs.insert("event".into(), ev.clone());
            }
            if tr.include_before_entities_in_pre {
                inputs.insert(
                    "before_entities".into(),
                    b_snap.entities_map(&self.inner.topo_order, &self.inner.state_types),
                );
            }
            let res = eval_model(pre_model, inputs, vec!["__result".into()]);
            portable = portable && res.portable;
            let scope_prefix = format!("{}.{}", self.inner.envelope.name, tr.def.name);
            for d in &res.diagnostics {
                let id_ov = normalize_assert_diag_id(d, &scope_prefix, &self.inner.diag_names);
                issues.push(core_diag_to_phase_issue(
                    d,
                    TransitionPhase::Precondition,
                    Some("__result"),
                    Some("before"),
                    id_ov,
                    None,
                ));
            }
            if !res.ok || has_error_issues(&issues) {
                return (false, None, sort_transition_issues(&issues), portable);
            }
        }

        let Some(ref comp_model) = tr.compute_model else {
            return (true, None, sort_transition_issues(&issues), portable);
        };

        let mut comp_inputs = IndexMap::new();
        comp_inputs.insert(
            "before".into(),
            b_snap.projected_state(&self.inner.state_root_type, &self.inner.state_types),
        );
        if let Some(ev) = bound_event {
            comp_inputs.insert("event".into(), ev.clone());
        }
        if tr.include_before_entities_in_compute {
            comp_inputs.insert(
                "before_entities".into(),
                b_snap.entities_map(&self.inner.topo_order, &self.inner.state_types),
            );
        }
        let comp_res = eval_model(comp_model, comp_inputs, vec!["__result".into()]);
        portable = portable && comp_res.portable;
        for d in &comp_res.diagnostics {
            issues.push(core_diag_to_phase_issue(
                d,
                TransitionPhase::Compute,
                Some("__result"),
                Some("after"),
                None,
                None,
            ));
        }
        let raw_next = comp_res.outputs_value.get("__result").cloned();
        let Some(next_val) = raw_next else {
            return (false, None, sort_transition_issues(&issues), portable);
        };
        if !comp_res.ok || has_error_issues(&issues) {
            return (false, None, sort_transition_issues(&issues), portable);
        }

        let (a_snap, a_issues, portable_a) = self.bind_and_validate_snapshot(
            next_val,
            TransitionPhase::AfterState,
            true,
            incremental,
        );
        portable = portable && portable_a;
        let a_has_err = has_error_issues(&a_issues);
        issues.extend(a_issues);
        if a_snap.is_none() || a_has_err {
            return (false, None, sort_transition_issues(&issues), portable);
        }

        (true, a_snap, sort_transition_issues(&issues), portable)
    }

    /// Execute a functional transition (`kind: function`) from `before` and `event`.
    pub fn apply(
        &self,
        before: impl IntoCoreValue,
        event: impl IntoCoreValue,
        options: Option<&ApplyTransitionOptions>,
    ) -> TransitionResult<CoreValue> {
        let _gc_scope = crate::semantics::lifetime::EngineGuard::new();
        let incremental = options.and_then(|o| o.incremental).unwrap_or(true);
        let tr_override = options.and_then(|o| o.transition.as_deref());

        let (b_snap, b_issues, portable_b) = self.bind_and_validate_snapshot(
            before.into_core_value(),
            TransitionPhase::BeforeState,
            false,
            incremental,
        );
        let (tr_opt, bound_ev, ev_issues) =
            self.resolve_transition_and_event(event.into_core_value(), tr_override);
        let mut early = b_issues;
        early.extend(ev_issues);

        let (Some(bs), Some(tr)) = (b_snap, tr_opt) else {
            let (issues, errors, warnings, infos) = slice_issues(early);
            return TransitionResult {
                ok: false,
                portable: portable_b,
                transition: tr_opt.map(|t| t.def.name.clone()),
                before_hash: None,
                after_hash: None,
                stuttering: None,
                before_state: None,
                after_state: None,
                diff: None,
                issues,
                errors,
                warnings,
                infos,
            };
        };
        if has_error_issues(&early) {
            let (issues, errors, warnings, infos) = slice_issues(early);
            return TransitionResult {
                ok: false,
                portable: portable_b,
                transition: Some(tr.def.name.clone()),
                before_hash: None,
                after_hash: None,
                stuttering: None,
                before_state: None,
                after_state: None,
                diff: None,
                issues,
                errors,
                warnings,
                infos,
            };
        }

        if tr.def.kind != TransitionKind::Function {
            let mut iss = make_issue(
                TransitionPhase::Compute,
                IrSeverity::Error,
                format!(
                    "cannot call apply() on relational transition '{}'; use check()",
                    tr.def.name
                ),
                "after",
                "$",
            );
            iss.code = Some("E4001".into());
            early.push(iss);
            let (issues, errors, warnings, infos) = slice_issues(early);
            return TransitionResult {
                ok: false,
                portable: portable_b,
                transition: Some(tr.def.name.clone()),
                before_hash: None,
                after_hash: None,
                stuttering: None,
                before_state: None,
                after_state: None,
                diff: None,
                issues,
                errors,
                warnings,
                infos,
            };
        }

        let (comp_ok, comp_snap_opt, comp_issues, comp_portable) =
            self.run_precondition_and_compute(&bs, tr, bound_ev.as_ref(), incremental);
        early.extend(comp_issues);
        if !comp_ok || comp_snap_opt.is_none() {
            let (issues, errors, warnings, infos) = slice_issues(early);
            return TransitionResult {
                ok: false,
                portable: portable_b && comp_portable,
                transition: Some(tr.def.name.clone()),
                before_hash: None,
                after_hash: None,
                stuttering: None,
                before_state: None,
                after_state: None,
                diff: None,
                issues,
                errors,
                warnings,
                infos,
            };
        }

        let asnap = comp_snap_opt.expect("checked");
        let diff = compute_state_diff_from_indexed(
            &bs.hash,
            &asnap.hash,
            &bs.index,
            &asnap.index,
            &self.inner.topo_order,
            &self.inner.state_types,
            Vec::new(),
        );
        let mut diff_core: Option<CoreValue> = None;

        let mut all_issues = early;
        all_issues.extend(self.eval_frame_policy(tr, &bs, bound_ev.as_ref(), &diff));
        all_issues.extend(self.eval_entity_invariants(
            &bs,
            &asnap,
            &diff,
            &mut diff_core,
            incremental,
        ));
        all_issues.extend(self.eval_post_and_state_invariants(
            &bs,
            &asnap,
            &diff,
            &mut diff_core,
            Some(tr),
            bound_ev.as_ref(),
            true,
        ));

        let (issues, errors, warnings, infos) = slice_issues(all_issues);
        let ok = errors.is_empty();
        TransitionResult {
            ok,
            portable: portable_b && comp_portable,
            transition: Some(tr.def.name.clone()),
            before_hash: Some(bs.hash),
            after_hash: Some(asnap.hash),
            stuttering: Some(diff.stuttering),
            before_state: Some(bs.bound_core),
            after_state: if ok { Some(asnap.bound_core) } else { None },
            diff: Some(diff),
            issues,
            errors,
            warnings,
            infos,
        }
    }

    /// Check whether `(before, event, after)` satisfies every phase, frame, invariant, and postcondition.
    pub fn check(
        &self,
        before: impl IntoCoreValue,
        event: impl IntoCoreValue,
        after: impl IntoCoreValue,
        options: Option<&CheckTransitionOptions>,
    ) -> TransitionResult<CoreValue> {
        let _gc_scope = crate::semantics::lifetime::EngineGuard::new();
        let incremental = options.and_then(|o| o.incremental).unwrap_or(true);
        let enforce_det = options
            .and_then(|o| o.enforce_deterministic_match)
            .unwrap_or(true);
        let tr_override = options.and_then(|o| o.transition.as_deref());

        let (b_snap, b_issues, portable_b) = self.bind_and_validate_snapshot(
            before.into_core_value(),
            TransitionPhase::BeforeState,
            false,
            incremental,
        );
        let (tr_opt, bound_ev, ev_issues) =
            self.resolve_transition_and_event(event.into_core_value(), tr_override);
        let mut early = b_issues;
        early.extend(ev_issues);

        let (Some(bs), Some(tr)) = (b_snap, tr_opt) else {
            let (issues, errors, warnings, infos) = slice_issues(early);
            return TransitionResult {
                ok: false,
                portable: portable_b,
                transition: tr_opt.map(|t| t.def.name.clone()),
                before_hash: None,
                after_hash: None,
                stuttering: None,
                before_state: None,
                after_state: None,
                diff: None,
                issues,
                errors,
                warnings,
                infos,
            };
        };
        if has_error_issues(&early) {
            let (issues, errors, warnings, infos) = slice_issues(early);
            return TransitionResult {
                ok: false,
                portable: portable_b,
                transition: Some(tr.def.name.clone()),
                before_hash: None,
                after_hash: None,
                stuttering: None,
                before_state: None,
                after_state: None,
                diff: None,
                issues,
                errors,
                warnings,
                infos,
            };
        }

        let (comp_ok, comp_snap_opt, comp_issues, comp_portable) =
            self.run_precondition_and_compute(&bs, tr, bound_ev.as_ref(), incremental);
        early.extend(comp_issues);
        if !comp_ok {
            let (issues, errors, warnings, infos) = slice_issues(early);
            return TransitionResult {
                ok: false,
                portable: portable_b && comp_portable,
                transition: Some(tr.def.name.clone()),
                before_hash: None,
                after_hash: None,
                stuttering: None,
                before_state: None,
                after_state: None,
                diff: None,
                issues,
                errors,
                warnings,
                infos,
            };
        }

        let (a_snap, a_issues, portable_a) = self.bind_and_validate_snapshot(
            after.into_core_value(),
            TransitionPhase::AfterState,
            false,
            incremental,
        );
        let a_has_err = has_error_issues(&a_issues);
        early.extend(a_issues);
        let Some(asnap) = a_snap else {
            let (issues, errors, warnings, infos) = slice_issues(early);
            return TransitionResult {
                ok: false,
                portable: portable_b && comp_portable && portable_a,
                transition: Some(tr.def.name.clone()),
                before_hash: None,
                after_hash: None,
                stuttering: None,
                before_state: None,
                after_state: None,
                diff: None,
                issues,
                errors,
                warnings,
                infos,
            };
        };
        if a_has_err {
            let (issues, errors, warnings, infos) = slice_issues(early);
            return TransitionResult {
                ok: false,
                portable: portable_b && comp_portable && portable_a,
                transition: Some(tr.def.name.clone()),
                before_hash: None,
                after_hash: None,
                stuttering: None,
                before_state: None,
                after_state: None,
                diff: None,
                issues,
                errors,
                warnings,
                infos,
            };
        }

        if tr.def.kind == TransitionKind::Function && enforce_det {
            if let Some(ref computed_snap) = comp_snap_opt {
                if computed_snap.hash != asnap.hash {
                    let mut iss = make_issue(
                        TransitionPhase::Postcondition,
                        IrSeverity::Error,
                        format!(
                            "observed after state does not match deterministic compute() output of '{}'",
                            tr.def.name
                        ),
                        "after",
                        "$",
                    );
                    iss.code = Some("E6001".into());
                    iss.id = Some(format!(
                        "{}.{}.__deterministic_match",
                        self.inner.envelope.name, tr.def.name
                    ));
                    iss.after_path = Some("$".into());
                    early.push(iss);
                }
            }
        }

        let diff = compute_state_diff_from_indexed(
            &bs.hash,
            &asnap.hash,
            &bs.index,
            &asnap.index,
            &self.inner.topo_order,
            &self.inner.state_types,
            Vec::new(),
        );
        let mut diff_core: Option<CoreValue> = None;

        let mut all_issues = early;
        all_issues.extend(self.eval_frame_policy(tr, &bs, bound_ev.as_ref(), &diff));
        all_issues.extend(self.eval_entity_invariants(
            &bs,
            &asnap,
            &diff,
            &mut diff_core,
            incremental,
        ));
        all_issues.extend(self.eval_post_and_state_invariants(
            &bs,
            &asnap,
            &diff,
            &mut diff_core,
            Some(tr),
            bound_ev.as_ref(),
            true,
        ));

        let (issues, errors, warnings, infos) = slice_issues(all_issues);
        let ok = errors.is_empty();
        TransitionResult {
            ok,
            portable: portable_b && comp_portable && portable_a,
            transition: Some(tr.def.name.clone()),
            before_hash: Some(bs.hash),
            after_hash: Some(asnap.hash),
            stuttering: Some(diff.stuttering),
            before_state: Some(bs.bound_core),
            after_state: if ok { Some(asnap.bound_core) } else { None },
            diff: Some(diff),
            issues,
            errors,
            warnings,
            infos,
        }
    }

    /// Execute a multi-step sequence of events forward from `initial_state` via [`apply`](Self::apply).
    pub fn simulate_trace(
        &self,
        initial_state: impl IntoCoreValue,
        steps: Vec<TraceStepInput>,
        options: Option<&SimulateTraceOptions>,
    ) -> TraceResult<CoreValue> {
        let _gc_scope = crate::semantics::lifetime::EngineGuard::new();
        let incremental = options.and_then(|o| o.incremental).unwrap_or(true);
        let stop_on_error = options.and_then(|o| o.stop_on_error).unwrap_or(true);
        let max_steps = options.and_then(|o| o.max_steps).unwrap_or(steps.len());

        let init = self.validate_state(initial_state.into_core_value(), None);
        if !init.ok || init.value.is_none() {
            let (issues, errors, warnings, infos) = slice_issues(init.issues);
            return TraceResult {
                ok: false,
                final_state: None,
                final_hash: None,
                states: Vec::new(),
                hashes: Vec::new(),
                steps: Vec::new(),
                issues,
                errors,
                warnings,
                infos,
            };
        }
        let init_val = init.value.expect("checked");
        let init_hash = init.hash.expect("checked");

        if steps.len() > max_steps {
            let mut max_iss = make_issue(
                TransitionPhase::Event,
                IrSeverity::Error,
                format!("trace length {} exceeds maxSteps={max_steps}", steps.len()),
                "event",
                "$",
            );
            max_iss.code = Some("E6001".into());
            max_iss.id = Some(format!("{}.__max_steps", self.inner.envelope.name));
            let mut all_iss = init.issues;
            all_iss.push(max_iss);
            let (issues, errors, warnings, infos) = slice_issues(all_iss);
            return TraceResult {
                ok: false,
                final_state: None,
                final_hash: None,
                states: vec![init_val],
                hashes: vec![init_hash],
                steps: Vec::new(),
                issues,
                errors,
                warnings,
                infos,
            };
        }

        let mut states = vec![init_val.clone()];
        let mut hashes = vec![init_hash];
        let mut step_results = Vec::with_capacity(steps.len());
        let mut all_issues = init.issues;
        let mut current = init_val;
        let mut ok = true;

        for (i, step) in steps.into_iter().enumerate() {
            let opts = ApplyTransitionOptions {
                transition: step.transition,
                incremental: Some(incremental),
            };
            let res = self.apply(current.clone(), step.event, Some(&opts));
            step_results.push(TraceStepResult {
                index: i,
                ok: res.ok,
                transition: res.transition,
                before_hash: res.before_hash,
                after_hash: res.after_hash.clone(),
                stuttering: res.stuttering,
                diff: res.diff,
                state: res.after_state.clone(),
                issues: res.issues.clone(),
            });
            all_issues.extend(res.issues);
            if let (true, Some(next)) = (res.ok, res.after_state) {
                current = next;
                states.push(current.clone());
                hashes.push(res.after_hash.expect("checked"));
            } else {
                ok = false;
                if stop_on_error {
                    break;
                }
            }
        }

        let (issues, errors, warnings, infos) = slice_issues(all_issues);
        let final_ok = ok && errors.is_empty();
        TraceResult {
            ok: final_ok,
            final_state: states.last().cloned(),
            final_hash: hashes.last().cloned(),
            states,
            hashes,
            steps: step_results,
            issues,
            errors,
            warnings,
            infos,
        }
    }

    /// Verify a recorded trace `[s_0, ..., s_n]` against `n` step events via [`check`](Self::check).
    pub fn check_trace(
        &self,
        states_in: Vec<CoreValue>,
        steps: Vec<TraceStepInput>,
        options: Option<&CheckTraceOptions>,
    ) -> TraceResult<CoreValue> {
        let _gc_scope = crate::semantics::lifetime::EngineGuard::new();
        let incremental = options.and_then(|o| o.incremental).unwrap_or(true);
        let enforce_det = options
            .and_then(|o| o.enforce_deterministic_match)
            .unwrap_or(true);

        if states_in.len() != steps.len() + 1 {
            let mut iss = make_issue(
                TransitionPhase::Event,
                IrSeverity::Error,
                format!(
                    "checkTrace expects states.length === steps.length + 1 (got {} vs {})",
                    states_in.len(),
                    steps.len()
                ),
                "event",
                "$",
            );
            iss.code = Some("E6001".into());
            iss.id = Some(format!("{}.__trace_length", self.inner.envelope.name));
            let (issues, errors, warnings, infos) = slice_issues(vec![iss]);
            return TraceResult {
                ok: false,
                final_state: None,
                final_hash: None,
                states: Vec::new(),
                hashes: Vec::new(),
                steps: Vec::new(),
                issues,
                errors,
                warnings,
                infos,
            };
        }

        let init = self.validate_state(states_in[0].clone(), None);
        if !init.ok || init.value.is_none() {
            let (issues, errors, warnings, infos) = slice_issues(init.issues);
            return TraceResult {
                ok: false,
                final_state: None,
                final_hash: None,
                states: Vec::new(),
                hashes: Vec::new(),
                steps: Vec::new(),
                issues,
                errors,
                warnings,
                infos,
            };
        }

        let mut out_states = vec![init.value.expect("checked")];
        let mut hashes = vec![init.hash.expect("checked")];
        let mut step_results = Vec::with_capacity(steps.len());
        let mut all_issues = init.issues;
        let mut ok = true;

        for (i, step) in steps.into_iter().enumerate() {
            let opts = CheckTransitionOptions {
                transition: step.transition,
                incremental: Some(incremental),
                enforce_deterministic_match: Some(enforce_det),
            };
            let res = self.check(
                states_in[i].clone(),
                step.event,
                states_in[i + 1].clone(),
                Some(&opts),
            );
            step_results.push(TraceStepResult {
                index: i,
                ok: res.ok,
                transition: res.transition,
                before_hash: res.before_hash,
                after_hash: res.after_hash.clone(),
                stuttering: res.stuttering,
                diff: res.diff,
                state: res.after_state.clone(),
                issues: res.issues.clone(),
            });
            all_issues.extend(res.issues);
            if !res.ok {
                ok = false;
            }
            if let Some(st) = res.after_state {
                out_states.push(st);
            }
            if let Some(h) = res.after_hash {
                hashes.push(h);
            }
        }

        let (issues, errors, warnings, infos) = slice_issues(all_issues);
        let final_ok = ok && errors.is_empty();
        TraceResult {
            ok: final_ok,
            final_state: if final_ok {
                out_states.last().cloned()
            } else {
                None
            },
            final_hash: if final_ok {
                hashes.last().cloned()
            } else {
                None
            },
            states: out_states,
            hashes,
            steps: step_results,
            issues,
            errors,
            warnings,
            infos,
        }
    }

    /// Perform an identity-aware 3-way merge check between `left` and `right` relative to `base`.
    pub fn check_concurrent_merge(
        &self,
        base: impl IntoCoreValue,
        left: impl IntoCoreValue,
        right: impl IntoCoreValue,
        options: Option<&CheckConcurrentMergeOptions>,
    ) -> MergeCheckResult<CoreValue> {
        let _gc_scope = crate::semantics::lifetime::EngineGuard::new();
        let policy = options
            .and_then(|o| o.policy)
            .unwrap_or(MergePolicy::DisjointEntityMerge);
        let incremental = options.and_then(|o| o.incremental).unwrap_or(true);

        let base_core = base.into_core_value();
        let (base_snap, base_issues, _) = self.bind_and_validate_snapshot(
            base_core.clone(),
            TransitionPhase::BeforeState,
            false,
            incremental,
        );
        let (left_snap, left_issues, _) = self.bind_and_validate_snapshot(
            left.into_core_value(),
            TransitionPhase::AfterState,
            false,
            incremental,
        );
        let (right_snap, right_issues, _) = self.bind_and_validate_snapshot(
            right.into_core_value(),
            TransitionPhase::AfterState,
            false,
            incremental,
        );
        let mut pre_raw = base_issues;
        pre_raw.extend(left_issues);
        pre_raw.extend(right_issues);
        let pre_issues = sort_transition_issues(&pre_raw);
        let (Some(bs), Some(ls), Some(rs)) = (base_snap, left_snap, right_snap) else {
            return MergeCheckResult {
                ok: false,
                policy,
                merged_state: None,
                merged_hash: None,
                conflicts: Vec::new(),
                issues: pre_issues,
            };
        };
        if has_error_issues(&pre_issues) {
            return MergeCheckResult {
                ok: false,
                policy,
                merged_state: None,
                merged_hash: None,
                conflicts: Vec::new(),
                issues: pre_issues,
            };
        }

        if policy == MergePolicy::OptimisticSerialize {
            if let Some(expected) = options.and_then(|o| o.expected_state_hash.as_deref()) {
                if bs.hash != expected {
                    let msg = format!(
                        "optimistic_serialize expected base hash {expected} but observed {}",
                        bs.hash
                    );
                    let conflict = MergeConflict {
                        kind: MergeConflictKind::ModifyModify,
                        entity_type: None,
                        key: None,
                        field: None,
                        path: "$".into(),
                        decl_path: "$".into(),
                        base: Some(CoreValue::Str(bs.hash.clone())),
                        left: None,
                        right: None,
                        message: msg.clone(),
                    };
                    let mut iss =
                        make_issue(TransitionPhase::Frame, IrSeverity::Error, msg, "$", "$");
                    iss.code = Some("E6001".into());
                    iss.id = Some(format!(
                        "{}.__optimistic_serialize",
                        self.inner.envelope.name
                    ));
                    let mut out_iss = pre_issues;
                    out_iss.push(iss);
                    return MergeCheckResult {
                        ok: false,
                        policy,
                        merged_state: None,
                        merged_hash: None,
                        conflicts: vec![conflict],
                        issues: sort_transition_issues(&out_iss),
                    };
                }
            }
        }

        if policy == MergePolicy::CustomDomainResolver {
            if let Some(ref cand) = options.and_then(|o| o.candidate_merged.clone()) {
                let inv_res = self.check_invariants(
                    base_core.clone(),
                    cand.clone(),
                    Some(&CheckInvariantsOptions {
                        incremental: Some(incremental),
                    }),
                );
                let mut combined = pre_issues;
                combined.extend(inv_res.issues);
                return MergeCheckResult {
                    ok: inv_res.ok,
                    policy,
                    merged_state: inv_res.after_state,
                    merged_hash: inv_res.after_hash,
                    conflicts: Vec::new(),
                    issues: sort_transition_issues(&combined),
                };
            }
        }

        let id_types: HashSet<&str> = self.inner.topo_order.iter().map(String::as_str).collect();
        let mut ctx = MergeCtx {
            state_types: &self.inner.state_types,
            id_types: &id_types,
            base_idx: &bs.index,
            left_idx: &ls.index,
            right_idx: &rs.index,
            policy,
            custom_resolver: options.and_then(|o| o.custom_resolver.as_ref()),
            conflicts: Vec::new(),
            merged_entities_list: Vec::new(),
        };

        let root_segs = vec![Seg::Name(Rc::from("$"))];
        let Some(merged_raw) = ctx.merge_values(
            Some(&self.inner.state_root_type),
            Some(&bs.bound_core),
            Some(&ls.bound_core),
            Some(&rs.bound_core),
            &root_segs,
            &root_segs,
            &root_segs,
            &root_segs,
        ) else {
            return MergeCheckResult {
                ok: false,
                policy,
                merged_state: None,
                merged_hash: None,
                conflicts: ctx.conflicts,
                issues: pre_issues,
            };
        };

        let pre_index = index_snapshot_entities(
            &merged_raw,
            &self.inner.state_root_type,
            &self.inner.state_types,
            &self.inner.identities_map,
            &self.inner.topo_order,
            &self.inner.envelope.name,
            TransitionPhase::AfterState,
        );
        let mut merged_lookup: HashMap<String, String> = HashMap::new();
        for (t_name, t_map) in &pre_index.by_type {
            for (k, ent) in t_map {
                merged_lookup.insert(format!("{t_name}\0{k}"), ent.path.clone());
            }
        }
        for (t, k, target_path) in &ctx.merged_entities_list {
            merged_lookup
                .entry(format!("{t}\0{k}"))
                .or_insert_with(|| target_path.clone());
        }

        fn resolve_tagged_refs(val: CoreValue, lookup: &HashMap<String, String>) -> CoreValue {
            match val {
                CoreValue::Str(ref s) => {
                    const PREFIX: &str = "__DECL_ID_REF__:";
                    if let Some(rest) = s.strip_prefix(PREFIX) {
                        if let Ok(Value::JArr(items)) = read_json(rest) {
                            if items.len() == 2 {
                                if let (Value::Str(t), Value::Str(k)) = (&items[0], &items[1]) {
                                    if let Some(found) = lookup.get(&format!("{t}\0{k}")) {
                                        return CoreValue::Str(found.clone());
                                    }
                                    return CoreValue::Str(format!(
                                        "$.__deleted_entity.{t}[{}]",
                                        json_str(k)
                                    ));
                                }
                            }
                        }
                    }
                    val
                }
                CoreValue::Array(items) => CoreValue::Array(
                    items
                        .into_iter()
                        .map(|it| resolve_tagged_refs(it, lookup))
                        .collect(),
                ),
                CoreValue::Object(entries) => CoreValue::Object(
                    entries
                        .into_iter()
                        .map(|(k, v)| (k, resolve_tagged_refs(v, lookup)))
                        .collect(),
                ),
                other => other,
            }
        }

        let resolved_raw = resolve_tagged_refs(merged_raw, &merged_lookup);
        let merged_clean = prepare_candidate_for_state_model(
            &resolved_raw,
            Some(&self.inner.state_root_type),
            &self.inner.state_types,
        );

        let inv_res = self.check_invariants(
            base_core,
            merged_clean,
            Some(&CheckInvariantsOptions {
                incremental: Some(incremental),
            }),
        );
        let mut all_issues = pre_issues;
        all_issues.extend(inv_res.issues);
        if !ctx.conflicts.is_empty() && policy == MergePolicy::DisjointEntityMerge {
            for c in &ctx.conflicts {
                let mut iss = make_issue(
                    TransitionPhase::Frame,
                    IrSeverity::Error,
                    c.message.clone(),
                    &c.path,
                    &c.decl_path,
                );
                iss.code = Some("E6001".into());
                iss.id = Some(format!("{}.__merge_conflict", self.inner.envelope.name));
                if let (Some(et), Some(k)) = (&c.entity_type, &c.key) {
                    iss.entity = Some(EntityIssueRef {
                        entity_type: et.clone(),
                        key: k.clone(),
                    });
                }
                all_issues.push(iss);
            }
        }
        let final_issues = sort_transition_issues(&all_issues);
        let ok = ctx.conflicts.is_empty() && inv_res.ok && !has_error_issues(&final_issues);
        MergeCheckResult {
            ok,
            policy,
            merged_state: inv_res.after_state,
            merged_hash: inv_res.after_hash,
            conflicts: ctx.conflicts,
            issues: final_issues,
        }
    }

    // ---------------- Typed Host Decode Helpers (`FromCoreValue`) ----------------

    /// Execute `apply()` and decode `after_state` into typed `S`, mapping overflow to `E5008`.
    pub fn apply_as<S: FromCoreValue>(
        &self,
        before: impl IntoCoreValue,
        event: impl IntoCoreValue,
        options: Option<&ApplyTransitionOptions>,
    ) -> TransitionResult<S> {
        let core_res = self.apply(before, event, options);
        convert_transition_result(core_res)
    }

    /// Execute `check()` and decode `before_state` / `after_state` into typed `S`.
    pub fn check_as<S: FromCoreValue>(
        &self,
        before: impl IntoCoreValue,
        event: impl IntoCoreValue,
        after: impl IntoCoreValue,
        options: Option<&CheckTransitionOptions>,
    ) -> TransitionResult<S> {
        let core_res = self.check(before, event, after, options);
        convert_transition_result(core_res)
    }

    // ---------------- Optional Serde Integration (`feature = "serde"`) ----------------

    /// Validate a `serde_json::Value` state snapshot (available with `--features serde`).
    #[cfg(feature = "serde")]
    pub fn validate_state_serde(
        &self,
        state: &serde_json::Value,
        options: Option<&ValidateStateOptions>,
    ) -> ValidateStateResult<serde_json::Value> {
        let core = crate::schema::serde_value_to_core_value(state);
        let res = self.validate_state(core, options);
        let mut all_iss = res.issues;
        let out_val =
            res.value.and_then(
                |v| match crate::schema::core_value_to_serde_value(&v, &[]) {
                    Ok(sv) => Some(sv),
                    Err(si) => {
                        all_iss.push(schema_issue_to_transition_issue(
                            &si,
                            TransitionPhase::BeforeState,
                        ));
                        None
                    }
                },
            );
        let (issues, errors, warnings, infos) = slice_issues(all_iss);
        let ok = errors.is_empty() && out_val.is_some();
        ValidateStateResult {
            ok,
            portable: res.portable,
            value: if ok { out_val } else { None },
            hash: if ok { res.hash } else { None },
            issues,
            errors,
            warnings,
            infos,
        }
    }

    /// Compute a canonical state SHA-256 hash directly from a `serde_json::Value`.
    #[cfg(feature = "serde")]
    pub fn state_hash_serde(&self, state: &serde_json::Value) -> Result<String, TransitionError> {
        let core = crate::schema::serde_value_to_core_value(state);
        self.state_hash(core)
    }

    /// Execute `apply()` directly over `serde_json::Value` state and event payloads.
    #[cfg(feature = "serde")]
    pub fn apply_serde(
        &self,
        before: &serde_json::Value,
        event: &serde_json::Value,
        options: Option<&ApplyTransitionOptions>,
    ) -> TransitionResult<serde_json::Value> {
        let b_core = crate::schema::serde_value_to_core_value(before);
        let e_core = crate::schema::serde_value_to_core_value(event);
        convert_serde_transition_result(self.apply(b_core, e_core, options))
    }

    /// Execute `check()` directly over `serde_json::Value` state, event, and candidate payloads.
    #[cfg(feature = "serde")]
    pub fn check_serde(
        &self,
        before: &serde_json::Value,
        event: &serde_json::Value,
        after: &serde_json::Value,
        options: Option<&CheckTransitionOptions>,
    ) -> TransitionResult<serde_json::Value> {
        let b_core = crate::schema::serde_value_to_core_value(before);
        let e_core = crate::schema::serde_value_to_core_value(event);
        let a_core = crate::schema::serde_value_to_core_value(after);
        convert_serde_transition_result(self.check(b_core, e_core, a_core, options))
    }

    // ---------------- Pure Host Adapters (§5.2) ----------------

    /// Wrap this contract into a pure reducer closure `(state, event) -> Result<CoreValue, TransitionError>`.
    pub fn to_reducer(
        &self,
        transition_name: Option<String>,
    ) -> impl Fn(CoreValue, CoreValue) -> Result<CoreValue, TransitionError> {
        let compiled = self.clone();
        move |state, event| {
            let opts = ApplyTransitionOptions {
                transition: transition_name.clone(),
                incremental: None,
            };
            let res = compiled.apply(state, event, Some(&opts));
            if !res.ok || res.after_state.is_none() {
                return Err(TransitionError::new(res.issues));
            }
            Ok(res.after_state.expect("checked"))
        }
    }

    /// Wrap this contract into a structured-result reducer `(state, event) -> TransitionResult<CoreValue>`.
    pub fn to_safe_reducer(
        &self,
        transition_name: Option<String>,
    ) -> impl Fn(CoreValue, CoreValue) -> TransitionResult<CoreValue> {
        let compiled = self.clone();
        move |state, event| {
            let opts = ApplyTransitionOptions {
                transition: transition_name.clone(),
                incremental: None,
            };
            compiled.apply(state, event, Some(&opts))
        }
    }

    /// Wrap this contract's precondition gate into a side-effect-free boolean guard predicate.
    pub fn to_guard(
        &self,
        transition_name: Option<String>,
    ) -> impl Fn(CoreValue, CoreValue) -> bool {
        let compiled = self.clone();
        move |state, event| {
            let _gc_scope = crate::semantics::lifetime::EngineGuard::new();
            let (b_snap, b_issues, _) = compiled.bind_and_validate_snapshot(
                state,
                TransitionPhase::BeforeState,
                false,
                true,
            );
            let Some(bs) = b_snap else {
                return false;
            };
            if has_error_issues(&b_issues) {
                return false;
            }
            let (tr_opt, bound_ev, ev_issues) =
                compiled.resolve_transition_and_event(event, transition_name.as_deref());
            let Some(tr) = tr_opt else {
                return false;
            };
            if has_error_issues(&ev_issues) {
                return false;
            }
            let Some(ref pre_model) = tr.precondition_model else {
                return true;
            };
            let mut inputs = IndexMap::new();
            inputs.insert(
                "before".into(),
                bs.projected_state(&compiled.inner.state_root_type, &compiled.inner.state_types),
            );
            if let Some(ev) = bound_ev {
                inputs.insert("event".into(), ev);
            }
            if tr.include_before_entities_in_pre {
                inputs.insert(
                    "before_entities".into(),
                    bs.entities_map(&compiled.inner.topo_order, &compiled.inner.state_types),
                );
            }
            let res = eval_model(pre_model, inputs, vec!["__result".into()]);
            res.ok
                && !res
                    .diagnostics
                    .iter()
                    .any(|d| d.severity == IrSeverity::Error)
        }
    }

    /// Wrap an arbitrary state updater closure `updater` with Stage 3 verification.
    pub fn wrap_updater<F>(
        &self,
        updater: F,
        transition_name: Option<String>,
    ) -> impl Fn(CoreValue, Option<CoreValue>) -> Result<CoreValue, TransitionError>
    where
        F: Fn(&CoreValue, Option<&CoreValue>) -> CoreValue,
    {
        let compiled = self.clone();
        move |before, event| {
            let candidate = updater(&before, event.as_ref());
            if transition_name.is_some() || event.is_some() {
                let ev = event.unwrap_or_else(|| CoreValue::Object(Vec::new()));
                let opts = CheckTransitionOptions {
                    transition: transition_name.clone(),
                    incremental: None,
                    enforce_deterministic_match: Some(false),
                };
                let res = compiled.check(before, ev, candidate, Some(&opts));
                if !res.ok || res.after_state.is_none() {
                    return Err(TransitionError::new(res.issues));
                }
                return Ok(res.after_state.expect("checked"));
            }
            let res = compiled.check_invariants(before, candidate, None);
            if !res.ok || res.after_state.is_none() {
                return Err(TransitionError::new(res.issues));
            }
            Ok(res.after_state.expect("checked"))
        }
    }
}

fn bs_hash(snap: &Option<ValidatedSnapshot>) -> String {
    snap.as_ref().map_or_else(String::new, |s| s.hash.clone())
}

fn schema_issue_to_transition_issue(si: &SchemaIssue, phase: TransitionPhase) -> TransitionIssue {
    let segs: Vec<Seg> = std::iter::once(Seg::Name(Rc::from("$")))
        .chain(si.path.iter().map(|ps| match ps {
            PathSeg::Key(k) => Seg::Name(Rc::from(k.as_str())),
            PathSeg::Index(i) => Seg::Idx(*i),
        }))
        .collect();
    let decl_path = path_str(&segs, None);
    let scope = match phase {
        TransitionPhase::BeforeState => Some("before"),
        TransitionPhase::Event => Some("event"),
        _ => Some("after"),
    };
    let mut iss = make_issue(
        phase,
        si.severity,
        si.message.clone(),
        scope_path_from_decl_path(scope, &decl_path),
        &decl_path,
    );
    iss.code = si.code.clone();
    iss.id = si.id.clone();
    if scope == Some("after") {
        iss.after_path = Some(decl_path);
    } else if scope == Some("before") {
        iss.before_path = Some(decl_path);
    }
    iss
}

fn convert_transition_result<S: FromCoreValue>(
    core_res: TransitionResult<CoreValue>,
) -> TransitionResult<S> {
    let mut all_iss = core_res.issues;
    let mut err_decode = false;
    let before_state = core_res.before_state.and_then(|v| {
        S::from_core_value(&v).map_or_else(
            |si| {
                all_iss.push(schema_issue_to_transition_issue(
                    &si,
                    TransitionPhase::BeforeState,
                ));
                err_decode = true;
                None
            },
            Some,
        )
    });
    let after_state = core_res.after_state.and_then(|v| {
        S::from_core_value(&v).map_or_else(
            |si| {
                all_iss.push(schema_issue_to_transition_issue(
                    &si,
                    TransitionPhase::AfterState,
                ));
                err_decode = true;
                None
            },
            Some,
        )
    });
    let (issues, errors, warnings, infos) = slice_issues(all_iss);
    TransitionResult {
        ok: core_res.ok && !err_decode && errors.is_empty(),
        portable: core_res.portable,
        transition: core_res.transition,
        before_hash: core_res.before_hash,
        after_hash: core_res.after_hash,
        stuttering: core_res.stuttering,
        before_state,
        after_state,
        diff: core_res.diff,
        issues,
        errors,
        warnings,
        infos,
    }
}

#[cfg(feature = "serde")]
fn convert_serde_transition_result(
    core_res: TransitionResult<CoreValue>,
) -> TransitionResult<serde_json::Value> {
    let mut all_iss = core_res.issues;
    let mut err_conv = false;
    let before_state = core_res.before_state.and_then(|v| {
        crate::schema::core_value_to_serde_value(&v, &[]).map_or_else(
            |si| {
                all_iss.push(schema_issue_to_transition_issue(
                    &si,
                    TransitionPhase::BeforeState,
                ));
                err_conv = true;
                None
            },
            Some,
        )
    });
    let after_state = core_res.after_state.and_then(|v| {
        crate::schema::core_value_to_serde_value(&v, &[]).map_or_else(
            |si| {
                all_iss.push(schema_issue_to_transition_issue(
                    &si,
                    TransitionPhase::AfterState,
                ));
                err_conv = true;
                None
            },
            Some,
        )
    });
    let (issues, errors, warnings, infos) = slice_issues(all_iss);
    TransitionResult {
        ok: core_res.ok && !err_conv && errors.is_empty(),
        portable: core_res.portable,
        transition: core_res.transition,
        before_hash: core_res.before_hash,
        after_hash: core_res.after_hash,
        stuttering: core_res.stuttering,
        before_state,
        after_state,
        diff: core_res.diff,
        issues,
        errors,
        warnings,
        infos,
    }
}

// ---------------- 3-Way Concurrent Merge Engine ----------------

fn map_entity_array_items<'v>(
    arr: &'v [CoreValue],
    prefix: &[Seg],
    idx: &SnapshotEntityIndex,
) -> (Vec<String>, HashMap<String, &'v CoreValue>) {
    let mut keys = Vec::with_capacity(arr.len());
    let mut by_key = HashMap::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let p = path_str(&append_seg_path(prefix, Seg::Idx(i)), None);
        let k = idx
            .by_path
            .get(&p)
            .map_or_else(|| format!("__idx_{i}"), |e| e.key.clone());
        keys.push(k.clone());
        by_key.insert(k, item);
    }
    (keys, by_key)
}

struct MergeCtx<'a> {
    state_types: &'a IndexMap<String, IrType>,
    id_types: &'a HashSet<&'a str>,
    base_idx: &'a SnapshotEntityIndex,
    left_idx: &'a SnapshotEntityIndex,
    right_idx: &'a SnapshotEntityIndex,
    policy: MergePolicy,
    custom_resolver: Option<&'a CustomConflictResolver>,
    conflicts: Vec<MergeConflict>,
    merged_entities_list: Vec<(String, String, String)>,
}

impl<'a> MergeCtx<'a> {
    fn values_norm_equal(
        &self,
        ty: Option<&IrType>,
        v1: Option<&CoreValue>,
        v2: Option<&CoreValue>,
        idx1: &SnapshotEntityIndex,
        idx2: &SnapshotEntityIndex,
    ) -> bool {
        match (v1, v2) {
            (None, None) => true,
            (Some(_), None) | (None, Some(_)) => false,
            (Some(a), Some(b)) => {
                let n1 = normalize_core_value_for_identity_diff(
                    a,
                    ty,
                    self.state_types,
                    &idx1.by_path,
                    true,
                );
                let n2 = normalize_core_value_for_identity_diff(
                    b,
                    ty,
                    self.state_types,
                    &idx2.by_path,
                    true,
                );
                canonical_core_value_to_json(&n1).ok() == canonical_core_value_to_json(&n2).ok()
            }
        }
    }

    fn encode_norm_ref_tag(&self, norm_val: &CoreValue, raw_val: &CoreValue) -> CoreValue {
        if let CoreValue::Object(entries) = norm_val {
            let is_id_ref = entries
                .iter()
                .find(|(k, _)| k == "__id_ref")
                .is_some_and(|(_, v)| matches!(v, CoreValue::Bool(true)));
            if is_id_ref {
                let t = entries
                    .iter()
                    .find(|(k, _)| k == "type")
                    .and_then(|(_, v)| match v {
                        CoreValue::Str(s) => Some(s.as_str()),
                        _ => None,
                    });
                let k = entries
                    .iter()
                    .find(|(k, _)| k == "key")
                    .and_then(|(_, v)| match v {
                        CoreValue::Str(s) => Some(s.as_str()),
                        _ => None,
                    });
                if let (Some(ts), Some(ks)) = (t, k) {
                    return CoreValue::Str(format!(
                        "__DECL_ID_REF__:[{},{}]",
                        json_str(ts),
                        json_str(ks)
                    ));
                }
            }
        }
        raw_val.clone()
    }

    fn tag_refs_from_branch(
        &self,
        val: &CoreValue,
        ty: Option<&IrType>,
        branch_idx: &SnapshotEntityIndex,
    ) -> CoreValue {
        let Some(t) = ty else {
            return val.clone();
        };
        if let IrType::Named { name, .. } = t {
            if name == "ref" {
                let norm = normalize_core_value_for_identity_diff(
                    val,
                    Some(t),
                    self.state_types,
                    &branch_idx.by_path,
                    false,
                );
                return self.encode_norm_ref_tag(&norm, val);
            }
        }
        let base_ty = resolve_base_ir_type(t, self.state_types).unwrap_or(t);
        match base_ty {
            IrType::Union(_) => {
                if let Some(arm) = unwrap_union_for_value(val, base_ty, self.state_types) {
                    self.tag_refs_from_branch(val, Some(arm), branch_idx)
                } else {
                    val.clone()
                }
            }
            IrType::Array { elem, .. } => match val {
                CoreValue::Array(items) => CoreValue::Array(
                    items
                        .iter()
                        .map(|it| self.tag_refs_from_branch(it, Some(elem), branch_idx))
                        .collect(),
                ),
                other => other.clone(),
            },
            IrType::Map { val: mv, .. } => match val {
                CoreValue::Object(entries) => CoreValue::Object(
                    entries
                        .iter()
                        .map(|(k, v)| {
                            (
                                k.clone(),
                                self.tag_refs_from_branch(v, Some(mv), branch_idx),
                            )
                        })
                        .collect(),
                ),
                other => other.clone(),
            },
            IrType::Record { .. } | IrType::Isect(_) => match val {
                CoreValue::Object(entries) => {
                    let (_, members, _) = collect_record_members_from_ir_type(t, self.state_types);
                    let mut out = Vec::with_capacity(entries.len());
                    for (k, v) in entries {
                        let mem = members.get(k);
                        if mem.is_some_and(|m| {
                            matches!(m.kind, MemberFieldKind::Derived | MemberFieldKind::Hidden)
                        }) {
                            continue;
                        }
                        out.push((
                            k.clone(),
                            self.tag_refs_from_branch(
                                v,
                                mem.and_then(|m| m.ty.as_ref()),
                                branch_idx,
                            ),
                        ));
                    }
                    CoreValue::Object(out)
                }
                other => other.clone(),
            },
            _ => val.clone(),
        }
    }

    fn resolve_conflict_choice(
        &mut self,
        conflict: MergeConflict,
        l_val: Option<&CoreValue>,
        r_val: Option<&CoreValue>,
    ) -> Option<CoreValue> {
        if self.policy == MergePolicy::CustomDomainResolver {
            if let Some(res_fn) = self.custom_resolver {
                return res_fn(&conflict);
            }
        }
        self.conflicts.push(conflict);
        l_val.or(r_val).cloned()
    }

    fn encode_norm_ref_opt(
        &self,
        nv: Option<&CoreValue>,
        rv: Option<&CoreValue>,
    ) -> Option<CoreValue> {
        match (nv, rv) {
            (Some(n), Some(r)) => Some(self.encode_norm_ref_tag(n, r)),
            (_, r) => r.cloned(),
        }
    }

    fn pick_ref_value(
        &mut self,
        ty: &IrType,
        v_base: Option<&CoreValue>,
        v_left: Option<&CoreValue>,
        v_right: Option<&CoreValue>,
        segs_merged: &[Seg],
    ) -> Option<CoreValue> {
        let nb = v_base.map(|v| {
            normalize_core_value_for_identity_diff(
                v,
                Some(ty),
                self.state_types,
                &self.base_idx.by_path,
                false,
            )
        });
        let nl = v_left.map(|v| {
            normalize_core_value_for_identity_diff(
                v,
                Some(ty),
                self.state_types,
                &self.left_idx.by_path,
                false,
            )
        });
        let nr = v_right.map(|v| {
            normalize_core_value_for_identity_diff(
                v,
                Some(ty),
                self.state_types,
                &self.right_idx.by_path,
                false,
            )
        });
        let sb = nb
            .as_ref()
            .and_then(|v| core_value_to_json(v).ok())
            .unwrap_or_else(|| "undefined".into());
        let sl = nl
            .as_ref()
            .and_then(|v| core_value_to_json(v).ok())
            .unwrap_or_else(|| "undefined".into());
        let sr = nr
            .as_ref()
            .and_then(|v| core_value_to_json(v).ok())
            .unwrap_or_else(|| "undefined".into());

        if sb == sl && sb == sr {
            return self.encode_norm_ref_opt(nl.as_ref().or(nb.as_ref()), v_left.or(v_base));
        }
        if sb != sl && sb == sr {
            return self.encode_norm_ref_opt(nl.as_ref(), v_left);
        }
        if sb == sl && sb != sr {
            return self.encode_norm_ref_opt(nr.as_ref(), v_right);
        }
        if sl == sr {
            return self.encode_norm_ref_opt(nl.as_ref(), v_left);
        }

        let dp = path_str(segs_merged, None);
        let field_name = segs_merged
            .last()
            .map(seg_text)
            .unwrap_or_else(|| "$".into());
        let conflict = MergeConflict {
            kind: MergeConflictKind::ModifyModify,
            entity_type: None,
            key: None,
            field: Some(field_name),
            path: dp.clone(),
            decl_path: dp.clone(),
            base: v_base.cloned(),
            left: v_left.cloned(),
            right: v_right.cloned(),
            message: format!("conflicting concurrent ref updates at {dp}"),
        };
        let picked = self.resolve_conflict_choice(conflict, v_left, v_right);
        if picked.as_ref() == v_left {
            return self.encode_norm_ref_opt(nl.as_ref(), v_left);
        }
        if picked.as_ref() == v_right {
            return self.encode_norm_ref_opt(nr.as_ref(), v_right);
        }
        picked
    }

    #[allow(clippy::too_many_arguments)]
    fn merge_entity_object(
        &mut self,
        ent_type: &str,
        ent_key: &str,
        elem_ty: &IrType,
        v_base: Option<&CoreValue>,
        v_left: Option<&CoreValue>,
        v_right: Option<&CoreValue>,
        segs_merged: &[Seg],
    ) -> Option<CoreValue> {
        match (v_base, v_left, v_right) {
            (None, Some(l), None) => {
                return Some(self.tag_refs_from_branch(l, Some(elem_ty), self.left_idx));
            }
            (None, None, Some(r)) => {
                return Some(self.tag_refs_from_branch(r, Some(elem_ty), self.right_idx));
            }
            (None, Some(l), Some(r)) => {
                if self.values_norm_equal(
                    Some(elem_ty),
                    Some(l),
                    Some(r),
                    self.left_idx,
                    self.right_idx,
                ) {
                    return Some(self.tag_refs_from_branch(l, Some(elem_ty), self.left_idx));
                }
                let dp = path_str(segs_merged, None);
                let conflict = MergeConflict {
                    kind: MergeConflictKind::AddAdd,
                    entity_type: Some(ent_type.into()),
                    key: Some(ent_key.into()),
                    field: None,
                    path: dp.clone(),
                    decl_path: dp,
                    base: None,
                    left: Some(l.clone()),
                    right: Some(r.clone()),
                    message: format!(
                        "concurrent conflicting additions of '{ent_type}' key {}",
                        json_str(ent_key)
                    ),
                };
                let picked = self.resolve_conflict_choice(conflict, Some(l), Some(r))?;
                if &picked == r {
                    return Some(self.tag_refs_from_branch(r, Some(elem_ty), self.right_idx));
                }
                return Some(self.tag_refs_from_branch(&picked, Some(elem_ty), self.left_idx));
            }
            _ => {}
        }

        let (Some(CoreValue::Object(be)), Some(CoreValue::Object(le)), Some(CoreValue::Object(re))) =
            (v_base, v_left, v_right)
        else {
            return v_left.or(v_right).or(v_base).cloned();
        };

        let (_, members, _) = collect_record_members_from_ir_type(elem_ty, self.state_types);
        let m_base: IndexMap<&str, &CoreValue> = be.iter().map(|(k, v)| (k.as_str(), v)).collect();
        let m_left: IndexMap<&str, &CoreValue> = le.iter().map(|(k, v)| (k.as_str(), v)).collect();
        let m_right: IndexMap<&str, &CoreValue> = re.iter().map(|(k, v)| (k.as_str(), v)).collect();

        let mut fields: Vec<&str> = Vec::new();
        for &k in m_base.keys().chain(m_left.keys()).chain(m_right.keys()) {
            if !fields.contains(&k) {
                fields.push(k);
            }
        }
        let mut out = Vec::with_capacity(fields.len());
        for f_name in fields {
            let mem = members.get(f_name);
            if mem.is_some_and(|m| {
                matches!(m.kind, MemberFieldKind::Derived | MemberFieldKind::Hidden)
            }) {
                continue;
            }
            let fb = m_base.get(f_name).copied();
            let fl = m_left.get(f_name).copied();
            let fr = m_right.get(f_name).copied();
            let f_ty = mem.and_then(|m| m.ty.as_ref());
            let f_segs = append_seg_path(segs_merged, Seg::Name(Rc::from(f_name)));
            let eq_bl = self.values_norm_equal(f_ty, fb, fl, self.base_idx, self.left_idx);
            let eq_br = self.values_norm_equal(f_ty, fb, fr, self.base_idx, self.right_idx);

            if eq_bl && eq_br {
                if let Some(v) = fl.or(fb) {
                    out.push((
                        f_name.into(),
                        self.tag_refs_from_branch(v, f_ty, self.left_idx),
                    ));
                }
            } else if !eq_bl && eq_br {
                if let Some(v) = fl {
                    out.push((
                        f_name.into(),
                        self.tag_refs_from_branch(v, f_ty, self.left_idx),
                    ));
                }
            } else if eq_bl && !eq_br {
                if let Some(v) = fr {
                    out.push((
                        f_name.into(),
                        self.tag_refs_from_branch(v, f_ty, self.right_idx),
                    ));
                }
            } else if self.values_norm_equal(f_ty, fl, fr, self.left_idx, self.right_idx) {
                if let Some(v) = fl {
                    out.push((
                        f_name.into(),
                        self.tag_refs_from_branch(v, f_ty, self.left_idx),
                    ));
                }
            } else {
                let resolved_f = f_ty.and_then(|t| resolve_base_ir_type(t, self.state_types));
                if matches!(resolved_f, Some(IrType::Map { .. } | IrType::Record { .. })) {
                    if let Some(nested) =
                        self.merge_values(f_ty, fb, fl, fr, &f_segs, &f_segs, &f_segs, &f_segs)
                    {
                        out.push((f_name.into(), nested));
                    }
                } else {
                    let dp = path_str(&f_segs, None);
                    let conflict = MergeConflict {
                        kind: MergeConflictKind::ModifyModify,
                        entity_type: Some(ent_type.into()),
                        key: Some(ent_key.into()),
                        field: Some(f_name.into()),
                        path: dp.clone(),
                        decl_path: dp,
                        base: fb.cloned(),
                        left: fl.cloned(),
                        right: fr.cloned(),
                        message: format!(
                            "conflicting concurrent updates to '{ent_type}'[{}].{f_name}",
                            json_str(ent_key)
                        ),
                    };
                    if let Some(picked) = self.resolve_conflict_choice(conflict, fl, fr) {
                        let branch_idx = if fr.is_some_and(|r| r == &picked) {
                            self.right_idx
                        } else {
                            self.left_idx
                        };
                        out.push((
                            f_name.into(),
                            self.tag_refs_from_branch(&picked, f_ty, branch_idx),
                        ));
                    }
                }
            }
        }
        Some(CoreValue::Object(out))
    }

    #[allow(clippy::too_many_arguments)]
    fn merge_entity_array(
        &mut self,
        ent_type: &str,
        elem_ty: &IrType,
        arr_base: &[CoreValue],
        arr_left: &[CoreValue],
        arr_right: &[CoreValue],
        segs_base: &[Seg],
        segs_left: &[Seg],
        segs_right: &[Seg],
        segs_merged: &[Seg],
    ) -> CoreValue {
        let (b_keys, b_map) = map_entity_array_items(arr_base, segs_base, self.base_idx);
        let (l_keys, l_map) = map_entity_array_items(arr_left, segs_left, self.left_idx);
        let (r_keys, r_map) = map_entity_array_items(arr_right, segs_right, self.right_idx);

        let common_keys: Vec<String> = b_keys
            .iter()
            .filter(|k| l_map.contains_key(*k) && r_map.contains_key(*k))
            .cloned()
            .collect();
        let order_left: Vec<String> = l_keys
            .iter()
            .filter(|k| common_keys.contains(k))
            .cloned()
            .collect();
        let order_right: Vec<String> = r_keys
            .iter()
            .filter(|k| common_keys.contains(k))
            .cloned()
            .collect();
        let left_reordered = order_left != common_keys;
        let right_reordered = order_right != common_keys;

        let build_ordered_keys = |primary: &[String], secondary: &[String], base: &[String]| {
            let mut out = Vec::new();
            let mut seen = HashSet::new();
            for list in [primary, secondary, base] {
                for k in list {
                    if seen.insert(k.clone()) {
                        out.push(k.clone());
                    }
                }
            }
            out
        };

        let ordered_keys = if left_reordered && right_reordered && order_left != order_right {
            let dp = path_str(segs_merged, None);
            let conflict = MergeConflict {
                kind: MergeConflictKind::Reorder,
                entity_type: Some(ent_type.into()),
                key: None,
                field: None,
                path: dp.clone(),
                decl_path: dp.clone(),
                base: None,
                left: Some(CoreValue::Array(
                    order_left.iter().cloned().map(CoreValue::Str).collect(),
                )),
                right: Some(CoreValue::Array(
                    order_right.iter().cloned().map(CoreValue::Str).collect(),
                )),
                message: format!("concurrent conflicting reorder of '{ent_type}' array at {dp}"),
            };
            self.resolve_conflict_choice(conflict, None, None);
            build_ordered_keys(&l_keys, &r_keys, &b_keys)
        } else if right_reordered && !left_reordered {
            build_ordered_keys(&r_keys, &l_keys, &b_keys)
        } else {
            build_ordered_keys(&l_keys, &r_keys, &b_keys)
        };

        let mut items_out = Vec::new();
        let mut out_idx = 0usize;
        for k in ordered_keys {
            let eb = b_map.get(&k).copied();
            let el = l_map.get(&k).copied();
            let er = r_map.get(&k).copied();
            let s_m = append_seg_path(segs_merged, Seg::Idx(out_idx));
            let dp = path_str(&s_m, None);

            match (eb, el, er) {
                (Some(_), None, None) => {}
                (Some(b_val), None, Some(r_val)) => {
                    let mod_right = !self.values_norm_equal(
                        Some(elem_ty),
                        Some(b_val),
                        Some(r_val),
                        self.base_idx,
                        self.right_idx,
                    );
                    if !mod_right {
                        continue;
                    }
                    let conflict = MergeConflict {
                        kind: MergeConflictKind::DeleteModify,
                        entity_type: Some(ent_type.into()),
                        key: Some(k.clone()),
                        field: None,
                        path: dp.clone(),
                        decl_path: dp.clone(),
                        base: Some(b_val.clone()),
                        left: None,
                        right: Some(r_val.clone()),
                        message: format!(
                            "left branch removed '{ent_type}' key {} while right branch modified it",
                            json_str(&k)
                        ),
                    };
                    if let Some(picked) = self.resolve_conflict_choice(conflict, None, Some(r_val))
                    {
                        items_out.push(self.tag_refs_from_branch(
                            &picked,
                            Some(elem_ty),
                            self.right_idx,
                        ));
                        self.merged_entities_list.push((ent_type.into(), k, dp));
                        out_idx += 1;
                    }
                }
                (Some(b_val), Some(l_val), None) => {
                    let mod_left = !self.values_norm_equal(
                        Some(elem_ty),
                        Some(b_val),
                        Some(l_val),
                        self.base_idx,
                        self.left_idx,
                    );
                    if !mod_left {
                        continue;
                    }
                    let conflict = MergeConflict {
                        kind: MergeConflictKind::DeleteModify,
                        entity_type: Some(ent_type.into()),
                        key: Some(k.clone()),
                        field: None,
                        path: dp.clone(),
                        decl_path: dp.clone(),
                        base: Some(b_val.clone()),
                        left: Some(l_val.clone()),
                        right: None,
                        message: format!(
                            "right branch removed '{ent_type}' key {} while left branch modified it",
                            json_str(&k)
                        ),
                    };
                    if let Some(picked) = self.resolve_conflict_choice(conflict, Some(l_val), None)
                    {
                        items_out.push(self.tag_refs_from_branch(
                            &picked,
                            Some(elem_ty),
                            self.left_idx,
                        ));
                        self.merged_entities_list.push((ent_type.into(), k, dp));
                        out_idx += 1;
                    }
                }
                _ => {
                    if let Some(merged) =
                        self.merge_entity_object(ent_type, &k, elem_ty, eb, el, er, &s_m)
                    {
                        items_out.push(merged);
                        self.merged_entities_list.push((ent_type.into(), k, dp));
                        out_idx += 1;
                    }
                }
            }
        }
        CoreValue::Array(items_out)
    }

    #[allow(clippy::too_many_arguments)]
    fn merge_values(
        &mut self,
        ty: Option<&IrType>,
        v_base: Option<&CoreValue>,
        v_left: Option<&CoreValue>,
        v_right: Option<&CoreValue>,
        segs_base: &[Seg],
        segs_left: &[Seg],
        segs_right: &[Seg],
        segs_merged: &[Seg],
    ) -> Option<CoreValue> {
        let resolved_ty = ty.and_then(|t| resolve_base_ir_type(t, self.state_types));
        if let Some(t) = ty {
            if matches!(t, IrType::Named { name, .. } if name == "ref") {
                return self.pick_ref_value(t, v_base, v_left, v_right, segs_merged);
            }
        }
        if let Some(IrType::Union(arms)) = resolved_ty {
            let has_ref = arms.iter().any(|a| {
                matches!(a, IrType::Named { name, .. } if name == "ref")
                    || find_ref_target_type_name(a, self.state_types, &mut HashSet::new()).is_some()
            });
            if has_ref {
                return self.pick_ref_value(
                    resolved_ty.expect("checked"),
                    v_base,
                    v_left,
                    v_right,
                    segs_merged,
                );
            }
        }
        if let Some(IrType::Array { elem, .. }) = resolved_ty {
            if let IrType::Named { name, .. } = elem.as_ref() {
                if self.id_types.contains(name.as_str()) {
                    let b_items = match v_base {
                        Some(CoreValue::Array(xs)) => xs.as_slice(),
                        _ => &[],
                    };
                    let l_items = match v_left {
                        Some(CoreValue::Array(xs)) => xs.as_slice(),
                        _ => &[],
                    };
                    let r_items = match v_right {
                        Some(CoreValue::Array(xs)) => xs.as_slice(),
                        _ => &[],
                    };
                    return Some(self.merge_entity_array(
                        name,
                        elem,
                        b_items,
                        l_items,
                        r_items,
                        segs_base,
                        segs_left,
                        segs_right,
                        segs_merged,
                    ));
                }
            }
        }
        if let Some(IrType::Map { val: mv, .. }) = resolved_ty {
            let m_b: HashMap<&str, &CoreValue> = match v_base {
                Some(CoreValue::Object(es)) => es.iter().map(|(k, v)| (k.as_str(), v)).collect(),
                _ => HashMap::new(),
            };
            let m_l: HashMap<&str, &CoreValue> = match v_left {
                Some(CoreValue::Object(es)) => es.iter().map(|(k, v)| (k.as_str(), v)).collect(),
                _ => HashMap::new(),
            };
            let m_r: HashMap<&str, &CoreValue> = match v_right {
                Some(CoreValue::Object(es)) => es.iter().map(|(k, v)| (k.as_str(), v)).collect(),
                _ => HashMap::new(),
            };
            let mut all_keys: BTreeSet<&str> = BTreeSet::new();
            all_keys.extend(m_b.keys().copied());
            all_keys.extend(m_l.keys().copied());
            all_keys.extend(m_r.keys().copied());
            let mut entries = Vec::new();
            for mk in all_keys {
                let vb = m_b.get(mk).copied();
                let vl = m_l.get(mk).copied();
                let vr = m_r.get(mk).copied();
                let seg = Seg::Key(Rc::from(mk));
                let sb = append_seg_path(segs_base, seg.clone());
                let sl = append_seg_path(segs_left, seg.clone());
                let sr = append_seg_path(segs_right, seg.clone());
                let sm = append_seg_path(segs_merged, seg);
                let dp = path_str(&sm, None);
                match (vb, vl, vr) {
                    (Some(_), None, None) => continue,
                    (Some(b), None, Some(r)) => {
                        if self.values_norm_equal(
                            Some(mv),
                            Some(b),
                            Some(r),
                            self.base_idx,
                            self.right_idx,
                        ) {
                            continue;
                        }
                        let c = MergeConflict {
                            kind: MergeConflictKind::DeleteModify,
                            entity_type: None,
                            key: None,
                            field: None,
                            path: dp.clone(),
                            decl_path: dp,
                            base: Some(b.clone()),
                            left: None,
                            right: Some(r.clone()),
                            message: format!(
                                "left branch deleted map key {} while right branch modified it",
                                json_str(mk)
                            ),
                        };
                        if let Some(picked) = self.resolve_conflict_choice(c, None, Some(r)) {
                            entries.push((
                                mk.to_string(),
                                self.tag_refs_from_branch(&picked, Some(mv), self.right_idx),
                            ));
                        }
                        continue;
                    }
                    (Some(b), Some(l), None) => {
                        if self.values_norm_equal(
                            Some(mv),
                            Some(b),
                            Some(l),
                            self.base_idx,
                            self.left_idx,
                        ) {
                            continue;
                        }
                        let c = MergeConflict {
                            kind: MergeConflictKind::DeleteModify,
                            entity_type: None,
                            key: None,
                            field: None,
                            path: dp.clone(),
                            decl_path: dp,
                            base: Some(b.clone()),
                            left: Some(l.clone()),
                            right: None,
                            message: format!(
                                "right branch deleted map key {} while left branch modified it",
                                json_str(mk)
                            ),
                        };
                        if let Some(picked) = self.resolve_conflict_choice(c, Some(l), None) {
                            entries.push((
                                mk.to_string(),
                                self.tag_refs_from_branch(&picked, Some(mv), self.left_idx),
                            ));
                        }
                        continue;
                    }
                    _ => {
                        if let Some(m) = self.merge_values(Some(mv), vb, vl, vr, &sb, &sl, &sr, &sm)
                        {
                            entries.push((mk.to_string(), m));
                        }
                    }
                }
            }
            return Some(CoreValue::Object(entries));
        }

        if let (Some(t), Some(IrType::Record { .. } | IrType::Isect(_))) = (ty, resolved_ty) {
            let (_, members, _) = collect_record_members_from_ir_type(t, self.state_types);
            let o_b: IndexMap<&str, &CoreValue> = match v_base {
                Some(CoreValue::Object(es)) => es.iter().map(|(k, v)| (k.as_str(), v)).collect(),
                _ => IndexMap::new(),
            };
            let o_l: IndexMap<&str, &CoreValue> = match v_left {
                Some(CoreValue::Object(es)) => es.iter().map(|(k, v)| (k.as_str(), v)).collect(),
                _ => IndexMap::new(),
            };
            let o_r: IndexMap<&str, &CoreValue> = match v_right {
                Some(CoreValue::Object(es)) => es.iter().map(|(k, v)| (k.as_str(), v)).collect(),
                _ => IndexMap::new(),
            };
            let mut keys = Vec::new();
            for &k in o_b.keys().chain(o_l.keys()).chain(o_r.keys()) {
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
            let mut out = Vec::with_capacity(keys.len());
            for f_name in keys {
                let mem = members.get(f_name);
                if mem.is_some_and(|m| {
                    matches!(m.kind, MemberFieldKind::Derived | MemberFieldKind::Hidden)
                }) {
                    continue;
                }
                let fb = o_b.get(f_name).copied();
                let fl = o_l.get(f_name).copied();
                let fr = o_r.get(f_name).copied();
                let f_ty = mem.and_then(|m| m.ty.as_ref());
                let seg = Seg::Name(Rc::from(f_name));
                let sb = append_seg_path(segs_base, seg.clone());
                let sl = append_seg_path(segs_left, seg.clone());
                let sr = append_seg_path(segs_right, seg.clone());
                let sm = append_seg_path(segs_merged, seg);
                let eq_bl = self.values_norm_equal(f_ty, fb, fl, self.base_idx, self.left_idx);
                let eq_br = self.values_norm_equal(f_ty, fb, fr, self.base_idx, self.right_idx);
                if eq_bl && eq_br {
                    if let Some(v) = fl.or(fb) {
                        out.push((
                            f_name.into(),
                            self.tag_refs_from_branch(v, f_ty, self.left_idx),
                        ));
                    }
                } else if !eq_bl && eq_br {
                    if let Some(v) = fl {
                        out.push((
                            f_name.into(),
                            self.tag_refs_from_branch(v, f_ty, self.left_idx),
                        ));
                    }
                } else if eq_bl && !eq_br {
                    if let Some(v) = fr {
                        out.push((
                            f_name.into(),
                            self.tag_refs_from_branch(v, f_ty, self.right_idx),
                        ));
                    }
                } else if self.values_norm_equal(f_ty, fl, fr, self.left_idx, self.right_idx) {
                    if let Some(v) = fl {
                        out.push((
                            f_name.into(),
                            self.tag_refs_from_branch(v, f_ty, self.left_idx),
                        ));
                    }
                } else if let Some(nested) = self.merge_values(f_ty, fb, fl, fr, &sb, &sl, &sr, &sm)
                {
                    out.push((f_name.into(), nested));
                }
            }
            return Some(CoreValue::Object(out));
        }

        let eq_bl = self.values_norm_equal(ty, v_base, v_left, self.base_idx, self.left_idx);
        let eq_br = self.values_norm_equal(ty, v_base, v_right, self.base_idx, self.right_idx);
        if eq_bl && eq_br {
            return v_left.or(v_base).cloned();
        }
        if !eq_bl && eq_br {
            return v_left.cloned();
        }
        if eq_bl && !eq_br {
            return v_right.cloned();
        }
        if self.values_norm_equal(ty, v_left, v_right, self.left_idx, self.right_idx) {
            return v_left.cloned();
        }

        let dp = path_str(segs_merged, None);
        let field_name = segs_merged
            .last()
            .map(seg_text)
            .unwrap_or_else(|| "$".into());
        let conflict = MergeConflict {
            kind: MergeConflictKind::ModifyModify,
            entity_type: None,
            key: None,
            field: Some(field_name),
            path: dp.clone(),
            decl_path: dp.clone(),
            base: v_base.cloned(),
            left: v_left.cloned(),
            right: v_right.cloned(),
            message: format!("conflicting concurrent modifications at {dp}"),
        };
        self.resolve_conflict_choice(conflict, v_left, v_right)
    }
}

// ---------------- Standalone Adapter Functions (§5.2) ----------------

/// Wrap `contract` into a pure reducer closure returning [`Result<CoreValue, TransitionError>`].
pub fn to_reducer(
    contract: &CompiledTransition,
    transition_name: Option<String>,
) -> impl Fn(CoreValue, CoreValue) -> Result<CoreValue, TransitionError> {
    contract.to_reducer(transition_name)
}

/// Wrap `contract` into a structured-result reducer returning [`TransitionResult<CoreValue>`].
pub fn to_safe_reducer(
    contract: &CompiledTransition,
    transition_name: Option<String>,
) -> impl Fn(CoreValue, CoreValue) -> TransitionResult<CoreValue> {
    contract.to_safe_reducer(transition_name)
}

/// Wrap `contract`'s precondition guard into a pure predicate `(state, event) -> bool`.
pub fn to_guard(
    contract: &CompiledTransition,
    transition_name: Option<String>,
) -> impl Fn(CoreValue, CoreValue) -> bool {
    contract.to_guard(transition_name)
}

/// Wrap a pure state updater function with [`CompiledTransition::wrap_updater`].
pub fn wrap_updater<F>(
    contract: &CompiledTransition,
    updater: F,
    transition_name: Option<String>,
) -> impl Fn(CoreValue, Option<CoreValue>) -> Result<CoreValue, TransitionError>
where
    F: Fn(&CoreValue, Option<&CoreValue>) -> CoreValue,
{
    contract.wrap_updater(updater, transition_name)
}

// ---------------- `compile_transition` ----------------

fn resolve_event_type_for_dispatch(
    tr: &TransitionRule,
    event_rename: &HashMap<String, String>,
    fallback_event_type: &IrType,
) -> Option<IrType> {
    if let Some(ref et) = tr.event_type {
        return Some(rewrite_type_refs(et, event_rename));
    }
    if let (Some(ref tf), Some(ref tv)) = (&tr.tag_field, &tr.tag_value) {
        return Some(IrType::Record {
            members: vec![IrMember {
                body: IrMemberBody::Required {
                    name: tf.clone(),
                    ty: IrType::Lit(tv.clone()),
                },
                annotations: Vec::new(),
                origin: None,
            }],
            open: true,
        });
    }
    if matches!(fallback_event_type, IrType::Named { .. }) {
        Some(fallback_event_type.clone())
    } else {
        None
    }
}

/// Compile a [`TransitionIrEnvelope`] into an executable [`CompiledTransition`].
pub fn compile_transition(
    envelope: &TransitionIrEnvelope,
    options: Option<&TransitionCompileOptions>,
) -> Result<CompiledTransition, TransitionError> {
    let ir_issues = validate_transition_ir(envelope, options);
    if has_error_issues(&ir_issues) {
        return Err(TransitionError::new(ir_issues));
    }
    compile_transition_validated(envelope.clone(), options)
}

/// Parse raw `transition-ir/v1` JSON and compile it into a [`CompiledTransition`].
pub fn compile_transition_json(
    json_text: &str,
    options: Option<&TransitionCompileOptions>,
) -> Result<CompiledTransition, TransitionError> {
    let parsed = parse_transition_ir(json_text, options);
    if !parsed.ok || parsed.envelope.is_none() {
        return Err(TransitionError::new(parsed.diagnostics));
    }
    compile_transition_validated(parsed.envelope.expect("checked"), options)
}

fn compile_transition_validated(
    parsed_env: TransitionIrEnvelope,
    options: Option<&TransitionCompileOptions>,
) -> Result<CompiledTransition, TransitionError> {
    let _gc_scope = crate::semantics::lifetime::EngineGuard::new();
    let allow_ext = options
        .map(|o| o.allow_extensions.as_slice())
        .unwrap_or(&[]);
    let mut compile_issues = Vec::new();

    let Some(state_info) =
        extract_root_model_info(&parsed_env.state_model, Some(&parsed_env.state_type))
    else {
        push_compile_err(
            &mut compile_issues,
            format!(
                "state_type '{}' could not be resolved in state_model",
                parsed_env.state_type
            ),
            "$.state_type",
        );
        return Err(TransitionError::new(compile_issues));
    };

    let state_res = compile_model(
        &state_info.normalized_envelope,
        &CompileOptions {
            allow_extensions: allow_ext.to_vec(),
        },
    );
    if !state_res.ok || state_res.model.is_none() {
        for d in &state_res.diagnostics {
            compile_issues.push(core_diag_to_phase_issue(
                d,
                TransitionPhase::Compile,
                Some(&state_info.strip_root),
                None,
                None,
                None,
            ));
        }
        return Err(TransitionError::new(compile_issues));
    }
    let state_model = state_res.model.expect("checked");

    let event_info = parsed_env
        .event_model
        .as_ref()
        .map(|em| extract_root_model_info(em, None));
    let mut event_model: Option<CompiledModel> = None;
    let mut resolved_event_info: Option<RootModelInfo> = None;
    if let Some(ev_opt) = event_info {
        let Some(ei) = ev_opt else {
            push_compile_err(
                &mut compile_issues,
                "event_model must declare a root type or input",
                "$.event_model",
            );
            return Err(TransitionError::new(compile_issues));
        };
        let ev_res = compile_model(
            &ei.normalized_envelope,
            &CompileOptions {
                allow_extensions: allow_ext.to_vec(),
            },
        );
        if !ev_res.ok || ev_res.model.is_none() {
            for d in &ev_res.diagnostics {
                compile_issues.push(core_diag_to_phase_issue(
                    d,
                    TransitionPhase::Compile,
                    Some(&ei.strip_root),
                    None,
                    None,
                    None,
                ));
            }
            return Err(TransitionError::new(compile_issues));
        }
        event_model = ev_res.model;
        resolved_event_info = Some(ei);
    }

    let (base_decls, event_rename) = merge_shared_decls(
        &state_info.decls,
        resolved_event_info
            .as_ref()
            .map_or(&[], |ei| ei.decls.as_slice()),
        &parsed_env.diagnostics,
    );
    let diag_names = collect_diagnostic_names(&base_decls);
    let default_event_root_type = resolved_event_info
        .as_ref()
        .map(|ei| rewrite_type_refs(&ei.root_type, &event_rename))
        .unwrap_or(IrType::Record {
            members: Vec::new(),
            open: true,
        });

    let (identities_map, topo_order, id_issues) =
        validate_and_order_identities(&parsed_env.identities, &state_info.types);
    compile_issues.extend(id_issues);
    if has_error_issues(&compile_issues) {
        return Err(TransitionError::new(compile_issues));
    }
    let id_types: HashSet<&str> = topo_order.iter().map(String::as_str).collect();

    let state_views = BuiltViews::build(
        ViewMode::State,
        "__SV_",
        &state_info.decls,
        &state_info.types,
        &state_model,
        &id_types,
        None,
    );
    let entity_views = BuiltViews::build(
        ViewMode::Entity,
        "__Ent_",
        &state_info.decls,
        &state_info.types,
        &state_model,
        &id_types,
        Some(&state_views),
    );
    let cand_views = BuiltViews::build(
        ViewMode::Candidate,
        "__Cand_",
        &state_info.decls,
        &state_info.types,
        &state_model,
        &id_types,
        None,
    );
    let (diff_decls, diff_root_type) = build_diff_root_ir_decls(&topo_order);
    let state_view_root_ir = rewrite_view_type_simple(
        ViewMode::State,
        "__SV_",
        &state_info.types,
        &state_model,
        &id_types,
        &state_info.root_type,
        None,
    );
    let cand_root_ir = rewrite_view_type_simple(
        ViewMode::Candidate,
        "__Cand_",
        &state_info.types,
        &state_model,
        &id_types,
        &state_info.root_type,
        None,
    );
    let before_entities_map_ir = build_entities_map_ir_type(&topo_order, "__Ent_");
    let after_entities_map_ir = build_entities_map_ir_type(&topo_order, "__Ent_");

    let make_input = |name: &str, ty: IrType| IrDecl {
        body: IrDeclBody::Input {
            name: name.into(),
            ty,
            fallback: None,
        },
        exported: false,
        annotations: Vec::new(),
        origin: None,
    };
    let make_output = |name: &str, ty: IrType, expr: IrExpr| IrDecl {
        body: IrDeclBody::Output {
            name: name.into(),
            ty,
            expr,
        },
        exported: true,
        annotations: Vec::new(),
        origin: None,
    };

    // Compile entity_invariants
    let mut compiled_entity_invs = Vec::new();
    for (i, ei) in parsed_env.entity_invariants.iter().enumerate() {
        let ei_type = ei.entity_type();
        if !identities_map.contains_key(ei_type) {
            push_compile_err(
                &mut compile_issues,
                format!(
                    "entity_invariant '{}' references undeclared identity type '{ei_type}'",
                    ei.name()
                ),
                format!("$.entity_invariants[{i}].type"),
            );
            continue;
        }
        let target_ir = &state_info.types[ei_type];
        let (_, rec_members, _) = collect_record_members_from_ir_type(target_ir, &state_info.types);

        match ei {
            TransitionEntityInvariant::Immutable {
                name,
                entity_type,
                fields,
                tail,
                ..
            } => {
                for f in fields {
                    if !rec_members.contains_key(f) {
                        push_compile_err(
                            &mut compile_issues,
                            format!(
                                "immutable field '{f}' does not exist on entity '{entity_type}'"
                            ),
                            format!("$.entity_invariants[{i}].fields"),
                        );
                    }
                }
                let diag_model = if let Some(tl) = tail {
                    let ent_ref = IrType::Named {
                        name: entity_views.map_name(entity_type),
                        args: Vec::new(),
                        preds: Vec::new(),
                        ext: None,
                    };
                    let mut decls = base_decls.clone();
                    decls.extend(state_views.view_decls.iter().cloned());
                    decls.extend(entity_views.view_decls.iter().cloned());
                    decls.push(make_input("before", state_view_root_ir.clone()));
                    decls.push(make_input("after", state_view_root_ir.clone()));
                    decls.push(make_input("before_entity", ent_ref.clone()));
                    decls.push(make_input("after_entity", ent_ref));
                    decls.push(make_input("entity_key", IrType::Prim("string".into())));
                    decls.push(make_output(
                        "__result",
                        IrType::Record {
                            members: vec![IrMember {
                                body: IrMemberBody::Assert {
                                    name: name.clone(),
                                    cond: IrExpr::Lit(IrScalar::Bool(false)),
                                    tail: Some(tl.clone()),
                                },
                                annotations: Vec::new(),
                                origin: None,
                            }],
                            open: false,
                        },
                        IrExpr::Obj(Vec::new()),
                    ));
                    let (m, iss) =
                        compile_synthetic_phase_model(decls, &format!("__imm_{name}"), allow_ext);
                    compile_issues.extend(iss);
                    m
                } else {
                    None
                };
                compiled_entity_invs.push(CompiledEntityInvariantRuntime::Immutable {
                    spec: ei.clone(),
                    fields: fields.clone(),
                    diag_model,
                });
            }
            TransitionEntityInvariant::Monotonic {
                name,
                entity_type,
                field,
                direction,
                tail,
                ..
            } => {
                let Some(mem) = rec_members.get(field) else {
                    push_compile_err(
                        &mut compile_issues,
                        format!(
                            "monotonic field '{field}' does not exist on entity '{entity_type}'"
                        ),
                        format!("$.entity_invariants[{i}].field"),
                    );
                    continue;
                };
                let field_ty = mem.ty.clone().or_else(|| {
                    resolve_derived_field_type_from_model(&state_model, Some(entity_type), field)
                });
                if !field_ty
                    .as_ref()
                    .is_some_and(|ft| is_numeric_or_quantity_ir(ft, &state_info.types))
                {
                    push_compile_err(
                        &mut compile_issues,
                        format!(
                            "monotonic field '{entity_type}.{field}' must have int, float, or quantity type"
                        ),
                        format!("$.entity_invariants[{i}].field"),
                    );
                    continue;
                }
                let ent_ref = IrType::Named {
                    name: entity_views.map_name(entity_type),
                    args: Vec::new(),
                    preds: Vec::new(),
                    ext: None,
                };
                let cmp_cond = IrExpr::Bin {
                    op: direction.ir_op().into(),
                    l: Box::new(IrExpr::Member {
                        x: Box::new(IrExpr::Name("after_entity".into())),
                        name: field.clone(),
                        safe: false,
                    }),
                    r: Box::new(IrExpr::Member {
                        x: Box::new(IrExpr::Name("before_entity".into())),
                        name: field.clone(),
                        safe: false,
                    }),
                };
                let mut decls = base_decls.clone();
                decls.extend(state_views.view_decls.iter().cloned());
                decls.extend(entity_views.view_decls.iter().cloned());
                decls.push(make_input("before_entity", ent_ref.clone()));
                decls.push(make_input("after_entity", ent_ref));
                decls.push(make_input("entity_key", IrType::Prim("string".into())));
                decls.push(make_output(
                    "__result",
                    IrType::Record {
                        members: vec![IrMember {
                            body: IrMemberBody::Assert {
                                name: name.clone(),
                                cond: cmp_cond,
                                tail: tail.clone(),
                            },
                            annotations: Vec::new(),
                            origin: None,
                        }],
                        open: false,
                    },
                    IrExpr::Obj(Vec::new()),
                ));
                let (m_opt, iss) =
                    compile_synthetic_phase_model(decls, &format!("__mono_{name}"), allow_ext);
                compile_issues.extend(iss);
                if let Some(model) = m_opt {
                    compiled_entity_invs.push(CompiledEntityInvariantRuntime::Monotonic {
                        spec: ei.clone(),
                        field: field.clone(),
                        model,
                        reflexive: direction.is_reflexive(),
                    });
                }
            }
            TransitionEntityInvariant::OnMatched {
                name,
                entity_type,
                cond,
                severity,
                tail,
            }
            | TransitionEntityInvariant::OnAdded {
                name,
                entity_type,
                cond,
                severity,
                tail,
            }
            | TransitionEntityInvariant::OnRemoved {
                name,
                entity_type,
                cond,
                severity,
                tail,
            } => {
                let rw_cond = rewrite_stage3_expr(cond);
                let rw_tail = tail.as_ref().map(rewrite_stage3_tail);
                let assert_mem = IrMember {
                    body: IrMemberBody::Assert {
                        name: name.clone(),
                        cond: rw_cond.clone(),
                        tail: rw_tail.clone(),
                    },
                    annotations: Vec::new(),
                    origin: None,
                };
                let free = members_free_names(std::slice::from_ref(&assert_mem));
                let include_entities =
                    free.contains("before_entities") || free.contains("after_entities");
                let include_diff = free.contains("diff");
                let needs_ref_context =
                    ir_type_has_ref(target_ir, &state_info.types, &mut HashSet::new());
                let is_added = matches!(ei, TransitionEntityInvariant::OnAdded { .. });
                let is_removed = matches!(ei, TransitionEntityInvariant::OnRemoved { .. });
                let is_matched = matches!(ei, TransitionEntityInvariant::OnMatched { .. });
                let include_before =
                    !is_added && (free.contains("before") || include_entities || needs_ref_context);
                let include_after = !is_removed
                    && (free.contains("after") || include_entities || needs_ref_context);
                let local_only = !free.contains("$referrers")
                    && !free.contains("before")
                    && !free.contains("after")
                    && !free.contains("before_entities")
                    && !free.contains("after_entities")
                    && !free.contains("diff");

                let ent_ref = IrType::Named {
                    name: entity_views.map_name(entity_type),
                    args: Vec::new(),
                    preds: Vec::new(),
                    ext: None,
                };
                let mut phase_decls = base_decls.clone();
                phase_decls.extend(state_views.view_decls.iter().cloned());
                phase_decls.extend(entity_views.view_decls.iter().cloned());
                phase_decls.extend(diff_decls.iter().cloned());
                if !is_added {
                    if include_before {
                        phase_decls.push(make_input("before", state_view_root_ir.clone()));
                    }
                    phase_decls.push(make_input("before_entity", ent_ref.clone()));
                }
                if !is_removed {
                    if include_after {
                        phase_decls.push(make_input("after", state_view_root_ir.clone()));
                    }
                    phase_decls.push(make_input("after_entity", ent_ref));
                }
                phase_decls.push(make_input("entity_key", IrType::Prim("string".into())));
                if is_matched {
                    phase_decls.push(make_input("moved", IrType::Prim("bool".into())));
                    phase_decls.push(make_input(
                        "modified_fields",
                        IrType::Array {
                            elem: Box::new(IrType::Prim("string".into())),
                            lo: None,
                            hi: None,
                            excl: false,
                        },
                    ));
                }
                if include_entities {
                    phase_decls.push(make_input(
                        "before_entities",
                        before_entities_map_ir.clone(),
                    ));
                    phase_decls.push(make_input("after_entities", after_entities_map_ir.clone()));
                }
                if include_diff {
                    phase_decls.push(make_input("diff", diff_root_type.clone()));
                }
                phase_decls.push(make_output(
                    "__result",
                    IrType::Record {
                        members: vec![assert_mem],
                        open: false,
                    },
                    IrExpr::Obj(Vec::new()),
                ));
                let (m_opt, iss) = compile_synthetic_phase_model(
                    phase_decls,
                    &format!("__ent_{}_{name}", ei.kind_str()),
                    allow_ext,
                );
                compile_issues.extend(iss);
                if let Some(model) = m_opt {
                    let rw_spec = match ei {
                        TransitionEntityInvariant::OnMatched { .. } => {
                            TransitionEntityInvariant::OnMatched {
                                name: name.clone(),
                                entity_type: entity_type.clone(),
                                cond: rw_cond,
                                severity: *severity,
                                tail: rw_tail,
                            }
                        }
                        TransitionEntityInvariant::OnAdded { .. } => {
                            TransitionEntityInvariant::OnAdded {
                                name: name.clone(),
                                entity_type: entity_type.clone(),
                                cond: rw_cond,
                                severity: *severity,
                                tail: rw_tail,
                            }
                        }
                        TransitionEntityInvariant::OnRemoved { .. } => {
                            TransitionEntityInvariant::OnRemoved {
                                name: name.clone(),
                                entity_type: entity_type.clone(),
                                cond: rw_cond,
                                severity: *severity,
                                tail: rw_tail,
                            }
                        }
                        _ => ei.clone(),
                    };
                    compiled_entity_invs.push(CompiledEntityInvariantRuntime::Predicate {
                        spec: rw_spec,
                        model,
                        local_only,
                        include_entities,
                        include_diff,
                        include_before,
                        include_after,
                    });
                }
            }
        }
    }

    // Union dispatch arm disjointness check (E4013)
    if parsed_env.transitions.len() > 1 {
        let mut dispatch_arms = Vec::new();
        let mut seen_tag_pairs = HashSet::new();
        for (i, tr) in parsed_env.transitions.iter().enumerate() {
            if let (Some(ref tf), Some(ref tv)) = (&tr.tag_field, &tr.tag_value) {
                let tk = format!("{tf}:{}", enc_scalar(tv));
                if !seen_tag_pairs.insert(tk.clone()) {
                    let mut iss = make_issue(
                        TransitionPhase::Compile,
                        IrSeverity::Error,
                        format!("overlapping dispatch tag {tk} on transition '{}'", tr.name),
                        format!("$.transitions[{i}]"),
                        "$",
                    );
                    iss.code = Some("E4013".into());
                    compile_issues.push(iss);
                }
            }
            if let Some(ref et) = tr.event_type {
                dispatch_arms.push(rewrite_type_refs(et, &event_rename));
            } else if let (Some(ref tf), Some(ref tv)) = (&tr.tag_field, &tr.tag_value) {
                dispatch_arms.push(IrType::Record {
                    members: vec![IrMember {
                        body: IrMemberBody::Required {
                            name: tf.clone(),
                            ty: IrType::Lit(tv.clone()),
                        },
                        annotations: Vec::new(),
                        origin: None,
                    }],
                    open: false,
                });
            }
        }
        if dispatch_arms.len() > 1 {
            let mut u_decls = base_decls.clone();
            u_decls.push(IrDecl {
                body: IrDeclBody::Type {
                    name: "__EventDispatchUnion".into(),
                    params: Vec::new(),
                    ty: IrType::Union(dispatch_arms),
                    tail: None,
                },
                exported: true,
                annotations: Vec::new(),
                origin: None,
            });
            let (_, iss) = compile_synthetic_phase_model(u_decls, "__dispatch_union", allow_ext);
            compile_issues.extend(iss);
        }
    }

    // Compile individual transitions
    let mut compiled_transitions = IndexMap::new();
    for (i, tr) in parsed_env.transitions.iter().enumerate() {
        let tr_event_ir =
            resolve_event_type_for_dispatch(tr, &event_rename, &default_event_root_type)
                .unwrap_or_else(|| default_event_root_type.clone());

        let mut tr_event_model = None;
        if let Some(ref et) = tr.event_type {
            let mut decls = base_decls.clone();
            decls.push(make_input("__event", rewrite_type_refs(et, &event_rename)));
            let (m, iss) =
                compile_synthetic_phase_model(decls, &format!("__event_{}", tr.name), allow_ext);
            compile_issues.extend(iss);
            tr_event_model = m;
        }

        let pre_members = rewrite_stage3_members(&tr.preconditions);
        let comp_expr = tr.compute.as_ref().map(rewrite_stage3_expr);
        let post_members = rewrite_stage3_members(&tr.postconditions);
        let pre_free = members_free_names(&pre_members);
        let mut comp_free = HashSet::new();
        if let Some(ref ce) = comp_expr {
            collect_expr_free_names(ce, &HashSet::new(), &mut comp_free);
        }
        let post_free = members_free_names(&post_members);

        let include_before_entities_in_pre = pre_free.contains("before_entities");
        let include_before_entities_in_compute = comp_free.contains("before_entities");
        let include_entities_in_post =
            post_free.contains("before_entities") || post_free.contains("after_entities");
        let include_diff_in_post = post_free.contains("diff");

        let precondition_model = if !pre_members.is_empty() {
            let mut decls = base_decls.clone();
            decls.extend(state_views.view_decls.iter().cloned());
            decls.extend(entity_views.view_decls.iter().cloned());
            decls.push(make_input("before", state_view_root_ir.clone()));
            decls.push(make_input("event", tr_event_ir.clone()));
            if include_before_entities_in_pre {
                decls.push(make_input(
                    "before_entities",
                    before_entities_map_ir.clone(),
                ));
            }
            decls.push(make_output(
                "__result",
                IrType::Record {
                    members: pre_members.clone(),
                    open: false,
                },
                IrExpr::Obj(Vec::new()),
            ));
            let (m, iss) =
                compile_synthetic_phase_model(decls, &format!("__pre_{}", tr.name), allow_ext);
            compile_issues.extend(iss);
            m
        } else {
            None
        };

        let compute_model = if let Some(ref ce) = comp_expr {
            let mut decls = base_decls.clone();
            decls.extend(state_views.view_decls.iter().cloned());
            decls.extend(cand_views.view_decls.iter().cloned());
            decls.extend(entity_views.view_decls.iter().cloned());
            decls.push(make_input("before", state_view_root_ir.clone()));
            decls.push(make_input("event", tr_event_ir.clone()));
            if include_before_entities_in_compute {
                decls.push(make_input(
                    "before_entities",
                    before_entities_map_ir.clone(),
                ));
            }
            decls.push(make_output("__result", cand_root_ir.clone(), ce.clone()));
            let (m, iss) =
                compile_synthetic_phase_model(decls, &format!("__compute_{}", tr.name), allow_ext);
            compile_issues.extend(iss);
            m
        } else {
            None
        };

        let mut mutable_rules = Vec::new();
        if let Some(ref frame) = tr.frame {
            for list in [
                frame.allow_add.as_deref(),
                frame.forbid_add.as_deref(),
                frame.allow_remove.as_deref(),
                frame.forbid_remove.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                for t_name in list {
                    if !identities_map.contains_key(t_name) {
                        push_compile_err(
                            &mut compile_issues,
                            format!(
                                "frame policy in '{}' references undeclared identity type '{t_name}'",
                                tr.name
                            ),
                            format!("$.transitions[{i}].frame"),
                        );
                    }
                }
            }
            if let Some(ref mut_ents) = frame.mutable_entities {
                for mr in mut_ents {
                    if !identities_map.contains_key(&mr.entity_type) {
                        push_compile_err(
                            &mut compile_issues,
                            format!(
                                "frame.mutable_entities in '{}' references undeclared identity type '{}'",
                                tr.name, mr.entity_type
                            ),
                            format!("$.transitions[{i}].frame"),
                        );
                        mutable_rules.push(CompiledMutableRuleRuntime { keys_model: None });
                        continue;
                    }
                    let keys_model = if let Some(ref ke_raw) = mr.keys_expr {
                        let ke = rewrite_stage3_expr(ke_raw);
                        let mut decls = base_decls.clone();
                        decls.extend(state_views.view_decls.iter().cloned());
                        decls.extend(entity_views.view_decls.iter().cloned());
                        decls.push(make_input("before", state_view_root_ir.clone()));
                        decls.push(make_input("event", tr_event_ir.clone()));
                        decls.push(make_input(
                            "before_entities",
                            before_entities_map_ir.clone(),
                        ));
                        decls.push(make_output(
                            "__keys",
                            IrType::Union(vec![
                                IrType::Prim("string".into()),
                                IrType::Array {
                                    elem: Box::new(IrType::Prim("string".into())),
                                    lo: None,
                                    hi: None,
                                    excl: false,
                                },
                            ]),
                            ke,
                        ));
                        let (m, iss) = compile_synthetic_phase_model(
                            decls,
                            &format!("__frame_keys_{}_{}", tr.name, mr.entity_type),
                            allow_ext,
                        );
                        compile_issues.extend(iss);
                        m
                    } else {
                        None
                    };
                    mutable_rules.push(CompiledMutableRuleRuntime { keys_model });
                }
            }
        }

        let postcondition_model = if !post_members.is_empty() {
            let mut decls = base_decls.clone();
            decls.extend(state_views.view_decls.iter().cloned());
            decls.extend(entity_views.view_decls.iter().cloned());
            decls.extend(diff_decls.iter().cloned());
            decls.push(make_input("before", state_view_root_ir.clone()));
            decls.push(make_input("after", state_view_root_ir.clone()));
            decls.push(make_input("event", tr_event_ir.clone()));
            if include_entities_in_post {
                decls.push(make_input(
                    "before_entities",
                    before_entities_map_ir.clone(),
                ));
                decls.push(make_input("after_entities", after_entities_map_ir.clone()));
            }
            if include_diff_in_post {
                decls.push(make_input("diff", diff_root_type.clone()));
            }
            decls.push(make_output(
                "__result",
                IrType::Record {
                    members: post_members.clone(),
                    open: false,
                },
                IrExpr::Obj(Vec::new()),
            ));
            let (m, iss) =
                compile_synthetic_phase_model(decls, &format!("__post_{}", tr.name), allow_ext);
            compile_issues.extend(iss);
            m
        } else {
            None
        };

        compiled_transitions.insert(
            tr.name.clone(),
            CompiledTransitionRuntime {
                def: TransitionRule {
                    name: tr.name.clone(),
                    kind: tr.kind,
                    tag_field: tr.tag_field.clone(),
                    tag_value: tr.tag_value.clone(),
                    event_type: tr.event_type.clone(),
                    preconditions: pre_members,
                    compute: comp_expr,
                    frame: tr.frame.clone(),
                    postconditions: post_members,
                },
                event_model: tr_event_model,
                precondition_model,
                compute_model,
                postcondition_model,
                mutable_rules,
                include_before_entities_in_pre,
                include_before_entities_in_compute,
                include_entities_in_post,
                include_diff_in_post,
            },
        );
    }

    // Compile state_invariants
    let state_invariant = if !parsed_env.state_invariants.is_empty() {
        let si_members = rewrite_stage3_members(&parsed_env.state_invariants);
        let si_free = members_free_names(&si_members);
        let include_entities =
            si_free.contains("before_entities") || si_free.contains("after_entities");
        let include_diff = si_free.contains("diff");
        let mut decls = base_decls;
        decls.extend(state_views.view_decls);
        decls.extend(entity_views.view_decls);
        decls.extend(diff_decls);
        decls.push(make_input("before", state_view_root_ir.clone()));
        decls.push(make_input("after", state_view_root_ir));
        if include_entities {
            decls.push(make_input("before_entities", before_entities_map_ir));
            decls.push(make_input("after_entities", after_entities_map_ir));
        }
        if include_diff {
            decls.push(make_input("diff", diff_root_type));
        }
        decls.push(make_output(
            "__result",
            IrType::Record {
                members: si_members,
                open: false,
            },
            IrExpr::Obj(Vec::new()),
        ));
        let (m_opt, iss) = compile_synthetic_phase_model(decls, "__state_invariants", allow_ext);
        compile_issues.extend(iss);
        m_opt.map(|model| CompiledStateInvariantRuntime {
            model,
            include_entities,
            include_diff,
        })
    } else {
        None
    };

    if has_error_issues(&compile_issues) {
        return Err(TransitionError::new(compile_issues));
    }

    let inner = CompiledTransitionInner {
        envelope: parsed_env,
        state_model,
        event_model,
        state_wrapper_key: state_info.wrapper_key,
        state_strip_root: state_info.strip_root,
        state_root_type: state_info.root_type,
        state_types: state_info.types,
        event_wrapper_key: resolved_event_info.as_ref().map(|e| e.wrapper_key.clone()),
        event_strip_root: resolved_event_info.as_ref().map(|e| e.strip_root.clone()),
        event_root_type: resolved_event_info.as_ref().map(|e| e.root_type.clone()),
        event_types: resolved_event_info.map(|e| e.types).unwrap_or_default(),
        identities_map,
        topo_order,
        entity_invariants: compiled_entity_invs,
        transitions: compiled_transitions,
        state_invariant,
        diag_names,
        validated_cache: RefCell::new(HashMap::new()),
        local_entity_cache: RefCell::new(HashMap::new()),
    };

    Ok(CompiledTransition {
        inner: Rc::new(inner),
    })
}

// ---------------- Typed `Transition::define` Rust DSL ----------------

/// Proxy accessing `before_entities.<EntityType>` / `after_entities.<EntityType>`.
#[derive(Clone, Default)]
pub struct EntityMapsScope {
    root_name: &'static str,
}

impl EntityMapsScope {
    /// Select the map of keyed entities for `target` (`before_entities.Service` / `after_entities.Service`).
    pub fn get(&self, target: impl Into<MatchTypeTarget>) -> SchemaExpr {
        let tname = resolve_target_name(target.into());
        SchemaExpr::from_ir(IrExpr::Member {
            x: Box::new(IrExpr::Name(self.root_name.into())),
            name: tname,
            safe: false,
        })
    }
}

/// Proxy accessing `diff.<EntityType>.added|removed|moved|modified|unchanged` inside Stage 3 rules.
#[derive(Clone)]
pub struct DiffTypeGroupScope {
    base: SchemaExpr,
}

impl DiffTypeGroupScope {
    /// Array of added entity keys (`diff.<Type>.added`).
    pub fn added(&self) -> SchemaExpr {
        self.base.prop("added")
    }
    /// Array of removed entity keys (`diff.<Type>.removed`).
    pub fn removed(&self) -> SchemaExpr {
        self.base.prop("removed")
    }
    /// Array of moved entity keys (`diff.<Type>.moved`).
    pub fn moved(&self) -> SchemaExpr {
        self.base.prop("moved")
    }
    /// Array of modified entity keys (`diff.<Type>.modified`).
    pub fn modified(&self) -> SchemaExpr {
        self.base.prop("modified")
    }
    /// Array of unchanged entity keys (`diff.<Type>.unchanged`).
    pub fn unchanged(&self) -> SchemaExpr {
        self.base.prop("unchanged")
    }
}

/// Root proxy for `diff` inside Stage 3 postconditions, entity invariants, and state invariants.
#[derive(Clone)]
pub struct DiffScope {
    /// `diff.stuttering` boolean expression.
    pub stuttering: SchemaExpr,
    /// `diff.has_changes` boolean expression.
    pub has_changes: SchemaExpr,
    /// `diff.before_hash` SHA-256 hex expression.
    pub before_hash: SchemaExpr,
    /// `diff.after_hash` SHA-256 hex expression.
    pub after_hash: SchemaExpr,
}

impl Default for DiffScope {
    fn default() -> Self {
        let base = SchemaExpr::from_ir(IrExpr::Name("diff".into()));
        Self {
            stuttering: base.prop("stuttering"),
            has_changes: base.prop("has_changes"),
            before_hash: base.prop("before_hash"),
            after_hash: base.prop("after_hash"),
        }
    }
}

impl DiffScope {
    /// Access `diff.<EntityType>` diff arrays.
    pub fn get(&self, target: impl Into<MatchTypeTarget>) -> DiffTypeGroupScope {
        let tname = resolve_target_name(target.into());
        DiffTypeGroupScope {
            base: SchemaExpr::from_ir(IrExpr::Member {
                x: Box::new(IrExpr::Name("diff".into())),
                name: tname,
                safe: false,
            }),
        }
    }
}

/// Scope passed to `Transition::on_matched`, `Transition::on_added`, and `Transition::on_removed` closures.
#[derive(Clone)]
pub struct EntityRuleScope {
    /// Projected `before` state snapshot.
    pub before: SchemaExpr,
    /// Projected `after` state snapshot.
    pub after: SchemaExpr,
    /// Entity snapshot in `before` (for `on_matched` / `on_removed`).
    pub before_entity: SchemaExpr,
    /// Entity snapshot in `after` (for `on_matched` / `on_added`).
    pub after_entity: SchemaExpr,
    /// Canonical formatted key of this entity.
    pub entity_key: SchemaExpr,
    /// Whether the matched entity moved between container paths.
    pub moved: SchemaExpr,
    /// Array of modified field names (`modified_fields`).
    pub modified_fields: SchemaExpr,
    /// Key-indexed entity map from `before`.
    pub before_entities: EntityMapsScope,
    /// Key-indexed entity map from `after`.
    pub after_entities: EntityMapsScope,
    /// Structural [`DiffScope`] handle.
    pub diff: DiffScope,
}

impl Default for EntityRuleScope {
    fn default() -> Self {
        Self {
            before: SchemaExpr::from_ir(IrExpr::Name("before".into())),
            after: SchemaExpr::from_ir(IrExpr::Name("after".into())),
            before_entity: SchemaExpr::from_ir(IrExpr::Name("before_entity".into())),
            after_entity: SchemaExpr::from_ir(IrExpr::Name("after_entity".into())),
            entity_key: SchemaExpr::from_ir(IrExpr::Name("entity_key".into())),
            moved: SchemaExpr::from_ir(IrExpr::Name("moved".into())),
            modified_fields: SchemaExpr::from_ir(IrExpr::Name("modified_fields".into())),
            before_entities: EntityMapsScope {
                root_name: "before_entities",
            },
            after_entities: EntityMapsScope {
                root_name: "after_entities",
            },
            diff: DiffScope::default(),
        }
    }
}

/// Scope passed to transition `preconditions`, `compute`, `frame.mutable_entities[].keys`, and `postconditions`.
#[derive(Clone)]
pub struct TransitionExprScope {
    /// Projected `before` state snapshot.
    pub before: SchemaExpr,
    /// Projected `after` state snapshot (available in `postconditions` and `state_invariants`).
    pub after: SchemaExpr,
    /// Bound event payload.
    pub event: SchemaExpr,
    /// Key-indexed entity map from `before`.
    pub before_entities: EntityMapsScope,
    /// Key-indexed entity map from `after`.
    pub after_entities: EntityMapsScope,
    /// Structural [`DiffScope`] handle.
    pub diff: DiffScope,
}

impl Default for TransitionExprScope {
    fn default() -> Self {
        Self {
            before: SchemaExpr::from_ir(IrExpr::Name("before".into())),
            after: SchemaExpr::from_ir(IrExpr::Name("after".into())),
            event: SchemaExpr::from_ir(IrExpr::Name("event".into())),
            before_entities: EntityMapsScope {
                root_name: "before_entities",
            },
            after_entities: EntityMapsScope {
                root_name: "after_entities",
            },
            diff: DiffScope::default(),
        }
    }
}

/// Literal scalar tag value accepted by `Transition::fn_def` and `Transition::relation`.
#[derive(Debug, Clone)]
pub enum TagScalar {
    /// String tag literal.
    Str(String),
    /// Signed integer tag literal.
    Int(i64),
    /// Boolean tag literal.
    Bool(bool),
    /// Null tag literal.
    Null,
}

impl From<&str> for TagScalar {
    fn from(s: &str) -> Self {
        Self::Str(s.to_string())
    }
}
impl From<String> for TagScalar {
    fn from(s: String) -> Self {
        Self::Str(s)
    }
}
impl From<i64> for TagScalar {
    fn from(n: i64) -> Self {
        Self::Int(n)
    }
}
impl From<bool> for TagScalar {
    fn from(b: bool) -> Self {
        Self::Bool(b)
    }
}

impl TagScalar {
    fn to_ir_scalar(&self) -> IrScalar {
        match self {
            Self::Str(s) => IrScalar::Str(s.clone()),
            Self::Int(n) => IrScalar::Int(n.to_string()),
            Self::Bool(b) => IrScalar::Bool(*b),
            Self::Null => IrScalar::Null,
        }
    }
}

/// Builder specification for a mutable entity clause inside [`FrameSpec`].
#[derive(Clone, Default)]
pub struct MutableEntitySpec {
    /// Entity target schema or name.
    pub entity: Option<MatchTypeTarget>,
    /// Optional expression returning allowed key string or array of key strings.
    pub keys_expr: Option<SchemaExpr>,
    /// Optional mutable field names (`None` allows all fields).
    pub fields: Option<Vec<String>>,
}

/// Frame policy specification passed to [`Transition::relation`].
#[derive(Clone)]
pub struct FrameSpec {
    /// Default policy for unmentioned entities/fields.
    pub default_policy: FrameDefaultPolicy,
    /// Mutable entity clauses.
    pub mutable_entities: Vec<MutableEntitySpec>,
    /// Entity types permitted to be added.
    pub allow_add: Vec<MatchTypeTarget>,
    /// Entity types forbidden from being added.
    pub forbid_add: Vec<MatchTypeTarget>,
    /// Entity types permitted to be removed.
    pub allow_remove: Vec<MatchTypeTarget>,
    /// Entity types forbidden from being removed.
    pub forbid_remove: Vec<MatchTypeTarget>,
}

impl Default for FrameSpec {
    fn default() -> Self {
        Self {
            default_policy: FrameDefaultPolicy::PreserveUnmentioned,
            mutable_entities: Vec::new(),
            allow_add: Vec::new(),
            forbid_add: Vec::new(),
            allow_remove: Vec::new(),
            forbid_remove: Vec::new(),
        }
    }
}

/// Specification for one transition built via [`Transition::fn_def`] or [`Transition::relation`].
#[derive(Clone)]
pub struct TransitionSpec {
    /// Functional or relational kind.
    pub kind: TransitionKind,
    /// Optional dispatch tag field name.
    pub tag_field: Option<String>,
    /// Optional dispatch tag literal value.
    pub tag_value: Option<TagScalar>,
    /// Optional narrowed event [`SchemaType`].
    pub event: Option<SchemaType>,
    /// Precondition rule items.
    pub preconditions: Vec<RuleItem>,
    /// Deterministic compute expression (`Function` only).
    pub compute: Option<SchemaExpr>,
    /// Relational frame specification (`Relation` only).
    pub frame: Option<FrameSpec>,
    /// Postcondition rule items.
    pub postconditions: Vec<RuleItem>,
}

/// Full specification accepted by [`Transition::define`].
#[derive(Clone)]
pub struct TransitionDefineSpec {
    /// Contract name.
    pub name: String,
    /// Root state [`SchemaType`].
    pub state: SchemaType,
    /// Optional root state type name override.
    pub state_type: Option<String>,
    /// Optional root event [`SchemaType`].
    pub event: Option<SchemaType>,
    /// Explicit named types registered into shared declarations.
    pub types: IndexMap<String, SchemaType>,
    /// Explicit shared diagnostic definitions.
    pub diagnostics: Vec<DiagnosticDef>,
    /// Explicit shared dimension definitions.
    pub dimensions: Vec<DimensionSpec>,
    /// Explicit shared unit definitions.
    pub units: Vec<UnitSpec>,
    /// Explicit shared module-level constants `(Option<SchemaType>, SchemaExpr)`.
    pub consts: IndexMap<String, (Option<SchemaType>, SchemaExpr)>,
    /// Persistent entity identity rules.
    pub identities: Vec<TransitionIdentity>,
    /// Entity invariant declarations.
    pub entity_invariants: Vec<TransitionEntityInvariant>,
    /// Global state invariant rules.
    pub state_invariants: Vec<RuleItem>,
    /// Named transition definitions.
    pub transitions: IndexMap<String, TransitionSpec>,
    /// Allowed extension names.
    pub allow_extensions: Vec<String>,
}

impl TransitionDefineSpec {
    /// Start a transition contract specification with `name` and root `state` schema.
    pub fn new(name: impl Into<String>, state: SchemaType) -> Self {
        Self {
            name: name.into(),
            state,
            state_type: None,
            event: None,
            types: IndexMap::new(),
            diagnostics: Vec::new(),
            dimensions: Vec::new(),
            units: Vec::new(),
            consts: IndexMap::new(),
            identities: Vec::new(),
            entity_invariants: Vec::new(),
            state_invariants: Vec::new(),
            transitions: IndexMap::new(),
            allow_extensions: Vec::new(),
        }
    }
}

/// Namespace of Stage 3 builders and helpers matching TS `Transition.*`.
pub struct Transition;

fn resolve_target_name(target: MatchTypeTarget) -> String {
    match target {
        MatchTypeTarget::Named(n) => n,
        MatchTypeTarget::Schema(s) => s
            .name()
            .map(str::to_string)
            .expect("schema passed to Transition DSL must have a name"),
    }
}

fn rule_item_to_ir_member(item: &RuleItem) -> IrMember {
    match item {
        RuleItem::Assert(a) => IrMember {
            body: IrMemberBody::Assert {
                name: a.name.clone(),
                cond: a.cond.ir.clone(),
                tail: a.tail.clone(),
            },
            annotations: Vec::new(),
            origin: None,
        },
        RuleItem::When(w) => IrMember {
            body: IrMemberBody::When {
                cond: w.cond.ir.clone(),
                body: w.body.iter().map(rule_item_to_ir_member).collect(),
            },
            annotations: Vec::new(),
            origin: None,
        },
    }
}

fn rule_items_to_cond_expr(items: &[RuleItem]) -> (IrExpr, Option<IrElseTail>) {
    fn item_to_cond(item: &RuleItem) -> (IrExpr, Option<IrElseTail>) {
        match item {
            RuleItem::Assert(a) => (a.cond.ir.clone(), a.tail.clone()),
            RuleItem::When(w) => {
                let (body_expr, tail) = rule_items_to_cond_expr(&w.body);
                let imp = IrExpr::Bin {
                    op: "||".into(),
                    l: Box::new(IrExpr::Un {
                        op: "!".into(),
                        x: Box::new(w.cond.ir.clone()),
                    }),
                    r: Box::new(body_expr),
                };
                (imp, tail)
            }
        }
    }
    if items.is_empty() {
        return (IrExpr::Lit(IrScalar::Bool(true)), None);
    }
    let mut parts = Vec::with_capacity(items.len());
    let mut first_tail = None;
    for it in items {
        let (e, tl) = item_to_cond(it);
        if first_tail.is_none() {
            first_tail = tl;
        }
        parts.push(e);
    }
    let mut acc = parts.remove(0);
    for rhs in parts {
        acc = IrExpr::Bin {
            op: "&&".into(),
            l: Box::new(acc),
            r: Box::new(rhs),
        };
    }
    (acc, first_tail)
}

impl Transition {
    /// Declare a universe-scoped or parent-scoped persistent entity identity.
    pub fn identity<I, S>(
        target: impl Into<MatchTypeTarget>,
        key: I,
        scope: IdentityScope,
        separator: Option<&str>,
    ) -> TransitionIdentity
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        TransitionIdentity {
            entity_type: resolve_target_name(target.into()),
            key: key.into_iter().map(Into::into).collect(),
            scope,
            separator: separator.map(str::to_string),
        }
    }

    /// Declare an immutability invariant on `fields` of `target`.
    pub fn immutable<I, S>(
        target: impl Into<MatchTypeTarget>,
        fields: I,
        name: Option<&str>,
        severity: Option<IrSeverity>,
        tail: Option<IrElseTail>,
    ) -> TransitionEntityInvariant
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let entity_type = resolve_target_name(target.into());
        let fs: Vec<String> = fields.into_iter().map(Into::into).collect();
        let inv_name = name
            .map(str::to_string)
            .unwrap_or_else(|| format!("immutable_{}", fs.join("_")));
        TransitionEntityInvariant::Immutable {
            name: inv_name,
            entity_type,
            fields: fs,
            severity,
            tail,
        }
    }

    /// Declare a monotonic numeric invariant on `field` of `target`.
    pub fn monotonic(
        target: impl Into<MatchTypeTarget>,
        field: impl Into<String>,
        direction: MonotonicDirection,
        name: Option<&str>,
        severity: Option<IrSeverity>,
        tail: Option<IrElseTail>,
    ) -> TransitionEntityInvariant {
        let entity_type = resolve_target_name(target.into());
        let f = field.into();
        let inv_name = name
            .map(str::to_string)
            .unwrap_or_else(|| format!("monotonic_{f}"));
        TransitionEntityInvariant::Monotonic {
            name: inv_name,
            entity_type,
            field: f,
            direction,
            severity,
            tail,
        }
    }

    /// Declare an entity invariant evaluated across matched `(before_entity, after_entity)` pairs.
    pub fn on_matched<F>(
        target: impl Into<MatchTypeTarget>,
        name: Option<&str>,
        builder: F,
    ) -> TransitionEntityInvariant
    where
        F: FnOnce(&EntityRuleScope) -> Vec<RuleItem>,
    {
        let entity_type = resolve_target_name(target.into());
        let rules = builder(&EntityRuleScope::default());
        let single_name = if rules.len() == 1 {
            match &rules[0] {
                RuleItem::Assert(a) => Some(a.name.clone()),
                _ => None,
            }
        } else {
            None
        };
        let (cond, tail) = rule_items_to_cond_expr(&rules);
        TransitionEntityInvariant::OnMatched {
            name: name
                .map(str::to_string)
                .or(single_name)
                .unwrap_or_else(|| "on_matched".into()),
            entity_type,
            cond,
            severity: None,
            tail,
        }
    }

    /// Declare an entity invariant evaluated on newly added entity instances.
    pub fn on_added<F>(
        target: impl Into<MatchTypeTarget>,
        name: Option<&str>,
        builder: F,
    ) -> TransitionEntityInvariant
    where
        F: FnOnce(&EntityRuleScope) -> Vec<RuleItem>,
    {
        let entity_type = resolve_target_name(target.into());
        let rules = builder(&EntityRuleScope::default());
        let single_name = if rules.len() == 1 {
            match &rules[0] {
                RuleItem::Assert(a) => Some(a.name.clone()),
                _ => None,
            }
        } else {
            None
        };
        let (cond, tail) = rule_items_to_cond_expr(&rules);
        TransitionEntityInvariant::OnAdded {
            name: name
                .map(str::to_string)
                .or(single_name)
                .unwrap_or_else(|| "on_added".into()),
            entity_type,
            cond,
            severity: None,
            tail,
        }
    }

    /// Declare an entity invariant evaluated on removed entity instances.
    pub fn on_removed<F>(
        target: impl Into<MatchTypeTarget>,
        name: Option<&str>,
        builder: F,
    ) -> TransitionEntityInvariant
    where
        F: FnOnce(&EntityRuleScope) -> Vec<RuleItem>,
    {
        let entity_type = resolve_target_name(target.into());
        let rules = builder(&EntityRuleScope::default());
        let single_name = if rules.len() == 1 {
            match &rules[0] {
                RuleItem::Assert(a) => Some(a.name.clone()),
                _ => None,
            }
        } else {
            None
        };
        let (cond, tail) = rule_items_to_cond_expr(&rules);
        TransitionEntityInvariant::OnRemoved {
            name: name
                .map(str::to_string)
                .or(single_name)
                .unwrap_or_else(|| "on_removed".into()),
            entity_type,
            cond,
            severity: None,
            tail,
        }
    }

    /// Construct an assertion item for `preconditions`, `postconditions`, `on_*`, and `state_invariants`.
    pub fn assert_rule(
        name: impl Into<String>,
        cond: impl Into<SchemaExpr>,
        tail: Option<AssertTail>,
    ) -> RuleItem {
        RuleItem::Assert(schema_assert_rule(name, cond, tail))
    }

    /// Construct a conditional `when` block over rule items.
    pub fn when<I>(cond: impl Into<SchemaExpr>, body: I) -> RuleItem
    where
        I: IntoIterator,
        I::Item: Into<RuleItem>,
    {
        RuleItem::When(schema_when_rule(cond, body))
    }

    /// Define a deterministic functional transition specification.
    pub fn fn_def(
        tag_field: Option<&str>,
        tag_value: Option<TagScalar>,
        event: Option<&SchemaType>,
        preconditions: impl FnOnce(&TransitionExprScope) -> Vec<RuleItem>,
        compute: impl FnOnce(&TransitionExprScope) -> SchemaExpr,
        postconditions: impl FnOnce(&TransitionExprScope) -> Vec<RuleItem>,
    ) -> TransitionSpec {
        let scope = TransitionExprScope::default();
        TransitionSpec {
            kind: TransitionKind::Function,
            tag_field: tag_field.map(str::to_string),
            tag_value,
            event: event.cloned(),
            preconditions: preconditions(&scope),
            compute: Some(compute(&scope)),
            frame: None,
            postconditions: postconditions(&scope),
        }
    }

    /// Define a relational transition specification governed by a frame policy and postconditions.
    pub fn relation(
        tag_field: Option<&str>,
        tag_value: Option<TagScalar>,
        event: Option<&SchemaType>,
        preconditions: impl FnOnce(&TransitionExprScope) -> Vec<RuleItem>,
        frame: impl FnOnce(&TransitionExprScope) -> FrameSpec,
        postconditions: impl FnOnce(&TransitionExprScope) -> Vec<RuleItem>,
    ) -> TransitionSpec {
        let scope = TransitionExprScope::default();
        TransitionSpec {
            kind: TransitionKind::Relation,
            tag_field: tag_field.map(str::to_string),
            tag_value,
            event: event.cloned(),
            preconditions: preconditions(&scope),
            compute: None,
            frame: Some(frame(&scope)),
            postconditions: postconditions(&scope),
        }
    }

    /// Build a portable `transition-ir/v1` envelope and compile it into a [`CompiledTransition`].
    pub fn define(spec: TransitionDefineSpec) -> Result<CompiledTransition, TransitionError> {
        let mut named_schemas: HashMap<usize, String> = HashMap::new();
        let mut schemas_by_name: IndexMap<String, SchemaType> = IndexMap::new();
        let mut diags_map: IndexMap<String, DiagnosticDef> = IndexMap::new();
        let mut auto_count = 0usize;
        let mut visited = BTreeSet::new();

        for d in &spec.diagnostics {
            diags_map.insert(d.inner.diag_name.clone(), d.clone());
        }
        for (nm, sc) in &spec.types {
            schemas_by_name.insert(nm.clone(), sc.clone());
            named_schemas.insert(sc.ptr_id(), nm.clone());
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
            &spec.state,
            &mut named_schemas,
            &mut diags_map,
            &mut schemas_by_name,
            &mut auto_count,
            &mut visited,
        );
        if let Some(ref ev) = spec.event {
            find_schema_named(
                ev,
                &mut named_schemas,
                &mut diags_map,
                &mut schemas_by_name,
                &mut auto_count,
                &mut visited,
            );
        }
        for tr in spec.transitions.values() {
            if let Some(ref et) = tr.event {
                find_schema_named(
                    et,
                    &mut named_schemas,
                    &mut diags_map,
                    &mut schemas_by_name,
                    &mut auto_count,
                    &mut visited,
                );
            }
        }

        let mut shared_decls = Vec::new();
        for dim in &spec.dimensions {
            shared_decls.push(IrDecl {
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
            shared_decls.push(IrDecl {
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
        for (cname, (cty, cexpr)) in &spec.consts {
            shared_decls.push(IrDecl {
                body: IrDeclBody::Const {
                    name: cname.clone(),
                    ty: cty
                        .as_ref()
                        .map(|t| resolve_ir_refs(t, &named_schemas, false)),
                    expr: cexpr.ir.clone(),
                },
                exported: true,
                annotations: Vec::new(),
                origin: None,
            });
        }
        let mut diag_decls = Vec::new();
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
            let dd = IrDecl {
                body: IrDeclBody::Diagnostic {
                    name: d.inner.diag_name.clone(),
                    params,
                    severity: d.inner.severity,
                    template: d.inner.template.clone(),
                },
                exported: true,
                annotations: Vec::new(),
                origin: None,
            };
            shared_decls.push(dd.clone());
            diag_decls.push(dd);
        }
        for (nm, sc) in &schemas_by_name {
            shared_decls.push(IrDecl {
                body: IrDeclBody::Type {
                    name: nm.clone(),
                    params: Vec::new(),
                    ty: resolve_ir_refs(sc, &named_schemas, true),
                    tail: None,
                },
                exported: true,
                annotations: sc.inner.annotations.clone(),
                origin: None,
            });
        }

        let state_type_name = spec.state_type.unwrap_or_else(|| {
            named_schemas
                .get(&spec.state.ptr_id())
                .cloned()
                .unwrap_or_else(|| "State".to_string())
        });
        let mut state_decls = shared_decls.clone();
        if !schemas_by_name.contains_key(&state_type_name) {
            state_decls.push(IrDecl {
                body: IrDeclBody::Type {
                    name: state_type_name.clone(),
                    params: Vec::new(),
                    ty: resolve_ir_refs(&spec.state, &named_schemas, true),
                    tail: None,
                },
                exported: true,
                annotations: spec.state.inner.annotations.clone(),
                origin: None,
            });
        }
        state_decls.push(IrDecl {
            body: IrDeclBody::Input {
                name: "state".into(),
                ty: IrType::Named {
                    name: state_type_name.clone(),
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
        let state_model = IrEnvelope {
            ir_version: IR_VERSION.into(),
            entry: "main".into(),
            modules: vec![IrModule {
                id: "main".into(),
                declarations: state_decls,
                origin: None,
            }],
            extensions: Vec::new(),
        };

        let event_model = spec.event.as_ref().map(|ev_sc| {
            let ev_type_name = named_schemas
                .get(&ev_sc.ptr_id())
                .cloned()
                .unwrap_or_else(|| "__Event".into());
            let mut ev_decls = shared_decls.clone();
            if !schemas_by_name.contains_key(&ev_type_name) {
                ev_decls.push(IrDecl {
                    body: IrDeclBody::Type {
                        name: ev_type_name.clone(),
                        params: Vec::new(),
                        ty: resolve_ir_refs(ev_sc, &named_schemas, true),
                        tail: None,
                    },
                    exported: true,
                    annotations: ev_sc.inner.annotations.clone(),
                    origin: None,
                });
            }
            ev_decls.push(IrDecl {
                body: IrDeclBody::Input {
                    name: "__value".into(),
                    ty: IrType::Named {
                        name: ev_type_name,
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
            IrEnvelope {
                ir_version: IR_VERSION.into(),
                entry: "event".into(),
                modules: vec![IrModule {
                    id: "event".into(),
                    declarations: ev_decls,
                    origin: None,
                }],
                extensions: Vec::new(),
            }
        });

        let state_invariants = spec
            .state_invariants
            .iter()
            .map(rule_item_to_ir_member)
            .collect();
        let transitions = spec
            .transitions
            .into_iter()
            .map(|(tname, ts)| TransitionRule {
                name: tname,
                kind: ts.kind,
                tag_field: ts.tag_field,
                tag_value: ts.tag_value.map(|tv| tv.to_ir_scalar()),
                event_type: ts
                    .event
                    .as_ref()
                    .map(|es| resolve_ir_refs(es, &named_schemas, false)),
                preconditions: ts
                    .preconditions
                    .iter()
                    .map(rule_item_to_ir_member)
                    .collect(),
                compute: ts.compute.map(|c| c.ir),
                frame: ts.frame.map(|fr| {
                    let mut_ents = if fr.mutable_entities.is_empty() {
                        None
                    } else {
                        Some(
                            fr.mutable_entities
                                .into_iter()
                                .map(|m| MutableEntityFrame {
                                    entity_type: m
                                        .entity
                                        .map(resolve_target_name)
                                        .unwrap_or_default(),
                                    keys_expr: m.keys_expr.map(|k| k.ir),
                                    fields: m.fields,
                                })
                                .collect(),
                        )
                    };
                    let map_opt = |v: Vec<MatchTypeTarget>| {
                        if v.is_empty() {
                            None
                        } else {
                            Some(v.into_iter().map(resolve_target_name).collect())
                        }
                    };
                    TransitionFrame {
                        default_policy: fr.default_policy,
                        mutable_entities: mut_ents,
                        allow_add: map_opt(fr.allow_add),
                        forbid_add: map_opt(fr.forbid_add),
                        allow_remove: map_opt(fr.allow_remove),
                        forbid_remove: map_opt(fr.forbid_remove),
                    }
                }),
                postconditions: ts
                    .postconditions
                    .iter()
                    .map(rule_item_to_ir_member)
                    .collect(),
            })
            .collect();

        let state_bigint_paths = collect_bigint_paths(&spec.state);
        let event_bigint_paths = spec
            .event
            .as_ref()
            .map(collect_bigint_paths)
            .unwrap_or_default();

        let env = TransitionIrEnvelope {
            transition_ir_version: TRANSITION_IR_VERSION.into(),
            name: spec.name,
            state_model,
            state_type: state_type_name,
            event_model,
            identities: spec.identities,
            entity_invariants: spec.entity_invariants,
            state_invariants,
            transitions,
            diagnostics: diag_decls,
            extensions: Vec::new(),
        };
        let opts = TransitionCompileOptions {
            allow_extensions: spec.allow_extensions,
            state_bigint_paths,
            event_bigint_paths,
            strict_js_safe_int: false,
        };
        compile_transition(&env, Some(&opts))
    }
}

fn collect_bigint_paths(schema: &SchemaType) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut visited = BTreeSet::new();
    fn walk(sc: &SchemaType, path: &str, out: &mut HashSet<String>, visited: &mut BTreeSet<usize>) {
        if sc.inner.bigint {
            out.insert(path.to_string());
            return;
        }
        let id = sc.ptr_id();
        if !visited.insert(id) {
            return;
        }
        match sc.kind() {
            HostKindTag::Nullable => {
                if let Some(ref inner) = sc.inner.nullable_inner {
                    walk(inner, path, out, visited);
                }
            }
            HostKindTag::Optional | HostKindTag::Default => {
                if let Some(ref inner) = sc.inner.inner_schema {
                    walk(inner, path, out, visited);
                }
            }
            HostKindTag::RefType => {
                if let Some(ref target) = sc.inner.ref_target {
                    walk(target, path, out, visited);
                }
            }
            HostKindTag::Array => {
                if let Some(ref elem) = sc.inner.elem_schema {
                    walk(elem, &format!("{path}[*]"), out, visited);
                }
            }
            HostKindTag::Map => {
                if let Some(ref vs) = sc.inner.val_schema {
                    walk(vs, &format!("{path}[*]"), out, visited);
                }
            }
            HostKindTag::Object => {
                for (k, p) in sc
                    .inner
                    .prop_schemas
                    .iter()
                    .chain(sc.inner.derived_types.iter())
                {
                    walk(p, &format_path_member(path, k), out, visited);
                }
            }
            HostKindTag::Union | HostKindTag::Isect => {
                for arm in &sc.inner.arms {
                    walk(arm, path, out, visited);
                }
            }
            _ => {}
        }
    }
    walk(schema, "$", &mut out, &mut visited);
    out
}

/// Convert a [`CoreValue`] integer range check against JS safe bounds (useful for portable host adapters).
pub fn is_js_safe_int(n: &BigInt) -> bool {
    let Ok(v) = i128::try_from(n) else {
        return false;
    };
    (JS_MIN_SAFE_INT..=JS_MAX_SAFE_INT).contains(&v)
}
