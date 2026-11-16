//! Stage 4: Parser-free AI Agent Workspace, Authority & Rule-Weakening Gate,
//! Tamper-Evident Hash-Chained Audit Trail, LLM Tool Projections, and
//! Transport-Neutral JSON-RPC 2.0 [`McpServerCore`] (`docs/design/09_stage4_mcp_agent_tools.md`).
//!
//! Imports zero parser (`crate::parse`), tree-sitter, or filesystem (`std::fs`)
//! APIs so the core stays sandboxing- and embedding-safe.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use indexmap::IndexMap;
use num_bigint::BigInt;
use sha2::{Digest, Sha256};

use crate::ast::TypeAst;
use crate::core_model::{
    compile_model, core_value_to_json, json_to_core_value, normalize_trace_path, CompileOptions,
    CompiledModel, CoreInput, CoreValue, EvaluateOptions, ModelSummary, RuntimeDependencyTrace,
    RuntimeRefEdge, StaticDependencyGraph, StaticDependencyNode, StaticDependencyNodeKind,
    StripRootSpec, TraceOptions,
};
use crate::ir::{
    parse_ir, serialize_ir, validate_ir_envelope, CoreDiagnostic, IrBound, IrDecl, IrDeclBody,
    IrElseTail, IrEnvelope, IrExpr, IrLocation, IrMember, IrMemberBody, IrScalar, IrSeverity,
    IrTemplatePart, IrType,
};
use crate::json_schema::{
    from_json_schema, to_json_schema, FromJsonSchemaOptions, LossPolicy, ToJsonSchemaOptions,
};
use crate::schema::CompiledSchema;
use crate::semantics::{json_str, parse_path, path_str, Seg};
use crate::subsume::subsumes;
use crate::transition::{
    compile_transition, parse_transition_ir, serialize_transition_ir, CheckConcurrentMergeOptions,
    CheckInvariantsOptions, CheckTraceOptions, CheckTransitionOptions, CompiledTransition,
    FrameDefaultPolicy, MergePolicy, SimulateTraceOptions, StateDiff, TraceStepInput,
    TransitionCompileOptions, TransitionEntityInvariant, TransitionFrame, TransitionIdentity,
    TransitionInspection, TransitionIrEnvelope, TransitionIssue, TransitionRule,
};

/// Current supported Model Context Protocol revision.
pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
/// Legacy Model Context Protocol revision accepted for client compatibility.
pub const MCP_LEGACY_PROTOCOL_VERSION: &str = "2024-11-05";

const JS_SAFE_INT_MIN: i128 = -9_007_199_254_740_991;
const JS_SAFE_INT_MAX: i128 = 9_007_199_254_740_991;

// ---------------- authority, policy, and error types ----------------

/// Authorization and gate rejection codes emitted by [`AgentWorkspace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthErrorCode {
    /// Policy mutation attempted under `rule_policy = "locked"`.
    AuthRuleLocked,
    /// Overwriting a pinned artifact or any existing ID under `"append_only"`.
    AuthRulePinned,
    /// Candidate model or transition weakens validation/frame/identity rules.
    AuthRuleWeakened,
    /// `expected_sha256` did not match the compiled contract digest.
    AuthHashMismatch,
    /// Runtime data evaluation/validation attempted under `data_policy = "inspect_only"`.
    AuthDataDenied,
    /// Non-portable extension rejected by `extension_policy`.
    AuthExtensionDenied,
    /// Host file argument or `$env:`/`env://` directive rejected by `secret_policy`.
    AuthSecretPathDenied,
}

impl AuthErrorCode {
    /// Canonical uppercase error code string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AuthRuleLocked => "AUTH_RULE_LOCKED",
            Self::AuthRulePinned => "AUTH_RULE_PINNED",
            Self::AuthRuleWeakened => "AUTH_RULE_WEAKENED",
            Self::AuthHashMismatch => "AUTH_HASH_MISMATCH",
            Self::AuthDataDenied => "AUTH_DATA_DENIED",
            Self::AuthExtensionDenied => "AUTH_EXTENSION_DENIED",
            Self::AuthSecretPathDenied => "AUTH_SECRET_PATH_DENIED",
        }
    }
}

/// Complete set of error codes returned by [`AgentWorkspace::call_tool_core`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolErrorCode {
    /// Authorization rejection code.
    Auth(AuthErrorCode),
    /// Unknown tool name.
    ToolNotFound,
    /// Unknown `model_id` or `transition_id`.
    ArtifactNotFound,
    /// Malformed or missing tool arguments.
    InvalidArguments,
    /// IR parse or compilation failure during policy registration.
    CompileError,
}

impl ToolErrorCode {
    /// Canonical uppercase error code string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auth(a) => a.as_str(),
            Self::ToolNotFound => "TOOL_NOT_FOUND",
            Self::ArtifactNotFound => "ARTIFACT_NOT_FOUND",
            Self::InvalidArguments => "INVALID_ARGUMENTS",
            Self::CompileError => "COMPILE_ERROR",
        }
    }
}

/// Policy controlling contract registration/replacement at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RulePolicy {
    /// Forbid runtime model or transition registration (`AUTH_RULE_LOCKED`).
    #[default]
    Locked,
    /// Permit adding new IDs only; forbid replacing existing or pinned contracts.
    AppendOnly,
    /// Permit replacing unpinned contracts subject to `forbid_rule_weakening`.
    Mutable,
}

impl RulePolicy {
    /// Canonical wire spelling (`"locked"`, `"append_only"`, `"mutable"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Locked => "locked",
            Self::AppendOnly => "append_only",
            Self::Mutable => "mutable",
        }
    }

    /// Parse a wire or CLI string into [`RulePolicy`].
    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "locked" => Some(Self::Locked),
            "append_only" | "append-only" => Some(Self::AppendOnly),
            "mutable" => Some(Self::Mutable),
            _ => None,
        }
    }
}

/// Policy controlling runtime data evaluation and validation tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DataPolicy {
    /// Permit metadata inspection, validation, evaluation, explain, impact, and transitions.
    #[default]
    ValidateAndEvaluate,
    /// Permit structural inspection only; deny runtime data execution (`AUTH_DATA_DENIED`).
    InspectOnly,
}

impl DataPolicy {
    /// Canonical wire spelling (`"validate_and_evaluate"` or `"inspect_only"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ValidateAndEvaluate => "validate_and_evaluate",
            Self::InspectOnly => "inspect_only",
        }
    }
}

/// Non-portable IR extension policy configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtensionPolicy {
    /// Permit extensions listed in `allowed_extensions` when `true`.
    pub allow_non_portable: bool,
    /// Sorted list of explicitly permitted extension identifiers.
    pub allowed_extensions: Vec<String>,
}

/// Secret redaction and host-file path restriction policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecretPolicy {
    /// Permit dynamic host path arguments within `allowed_roots`.
    pub allow_dynamic_files: bool,
    /// Permitted host root prefixes when `allow_dynamic_files` is `true`.
    pub allowed_roots: Vec<String>,
    /// Canonical Decl path patterns redacted to `"[REDACTED]"` in outputs/states.
    pub redact_paths: Vec<String>,
}

/// Caller-supplied authority policy configuration for [`AgentWorkspace::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorityPolicy {
    /// Rule registration/mutation mode (`None` defaults to [`RulePolicy::Locked`]).
    pub rule_policy: Option<RulePolicy>,
    /// Reject updates that weaken rules (`None` defaults to `true`).
    pub forbid_rule_weakening: Option<bool>,
    /// Advertise `policy_register_*` tools in `to_tool_definitions` even when locked (`None` -> `false`).
    pub advertise_locked_policy_tools: Option<bool>,
    /// Data execution mode (`None` defaults to [`DataPolicy::ValidateAndEvaluate`]).
    pub data_policy: Option<DataPolicy>,
    /// Non-portable extension controls.
    pub extension_policy: Option<ExtensionPolicy>,
    /// Dynamic path and output redaction controls.
    pub secret_policy: Option<SecretPolicy>,
}

impl Default for AuthorityPolicy {
    fn default() -> Self {
        Self {
            rule_policy: Some(RulePolicy::Locked),
            forbid_rule_weakening: Some(true),
            advertise_locked_policy_tools: Some(false),
            data_policy: Some(DataPolicy::ValidateAndEvaluate),
            extension_policy: Some(ExtensionPolicy::default()),
            secret_policy: Some(SecretPolicy::default()),
        }
    }
}

/// Resolved authority policy with defaults applied and lists canonically sorted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAuthorityPolicy {
    /// Active rule policy.
    pub rule_policy: RulePolicy,
    /// Whether rule weakening is rejected.
    pub forbid_rule_weakening: bool,
    /// Whether locked policy tools appear in `tools/list`.
    pub advertise_locked_policy_tools: bool,
    /// Active data execution policy.
    pub data_policy: DataPolicy,
    /// Resolved extension policy.
    pub extension_policy: ExtensionPolicy,
    /// Resolved secret policy.
    pub secret_policy: SecretPolicy,
}

/// Severity downgrade entry recorded by [`compute_rule_delta`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeverityDowngrade {
    /// Canonical constraint or diagnostic identifier.
    pub id: String,
    /// Previous severity.
    pub from: IrSeverity,
    /// New weaker severity.
    pub to: IrSeverity,
}

/// Structural and semantic rule diff produced by [`compute_model_rule_delta`] / [`compute_transition_rule_delta`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleDelta {
    /// `true` iff any weakening, narrowing relaxation, identity removal, frame loosening, or extension addition occurred.
    pub rule_weakened: bool,
    /// Human-readable weakening reasons, sorted and deduplicated.
    pub reasons: Vec<String>,
    /// Added constraints or strengthened conjuncts, sorted.
    pub added_constraints: Vec<String>,
    /// Removed or non-conjunctively modified constraints, sorted.
    pub removed_constraints: Vec<String>,
    /// Severity downgrades sorted by `id`.
    pub downgraded_severities: Vec<SeverityDowngrade>,
    /// Loosened transition frame clauses, sorted.
    pub loosened_frames: Vec<String>,
    /// Removed or altered persistent entity identities, sorted.
    pub removed_identities: Vec<String>,
    /// Newly declared extensions, sorted.
    pub added_extensions: Vec<String>,
}

/// Tamper-evident hash-chained audit record maintained by [`AgentWorkspace`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecord {
    /// Zero-based sequential record index.
    pub seq: usize,
    /// Origin action (`"init_register"` or `"tool_call"`).
    pub action: String,
    /// Canonical tool or registration label.
    pub tool: String,
    /// Optional target `model_id` or `transition_id`.
    pub target_id: Option<String>,
    /// Outcome status (`"allowed"`, `"denied"`, or `"error"`).
    pub status: String,
    /// Authorization rejection code when `status == "denied"`.
    pub auth_code: Option<AuthErrorCode>,
    /// Previous SHA-256 contract digest when replacing an artifact.
    pub prev_artifact_sha256: Option<String>,
    /// Registered/candidate SHA-256 contract digest.
    pub artifact_sha256: Option<String>,
    /// SHA-256 digest of canonically sorted arguments.
    pub args_sha256: String,
    /// Whether the action completed cleanly (`ok: true`).
    pub result_ok: bool,
    /// Structural rule delta computed on contract replacement.
    pub rule_delta: Option<RuleDelta>,
    /// Previous record's `entry_hash` (64 zeroes for `seq == 0`).
    pub prev_entry_hash: String,
    /// SHA-256 hex digest of this record's canonical JSON preimage.
    pub entry_hash: String,
}

/// LLM / protocol tool definition projection format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolSchemaFormat {
    /// Model Context Protocol `tools/list` entry shape.
    Mcp,
    /// OpenAI function calling tool schema shape.
    OpenAi,
    /// Anthropic Messages API tool schema shape.
    Anthropic,
}

/// Options accepted by artifact pre-registration methods on [`AgentWorkspace`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegisterArtifactOptions {
    /// Pin contract against runtime replacement (`None` defaults to `true` on preload, `false` on policy registration).
    pub pinned: Option<bool>,
    /// Required canonical SHA-256 contract digest (`AUTH_HASH_MISMATCH` on mismatch).
    pub expected_sha256: Option<String>,
    /// Optional source path label displayed in `registry_list`.
    pub source: Option<String>,
}

/// Registration outcome summary returned by `register_model` / `register_schema` / `register_transition`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredArtifactInfo {
    /// Registered identifier.
    pub id: String,
    /// Canonical SHA-256 digest of the normalized IR contract.
    pub contract_sha256: String,
    /// `true` when zero non-portable extensions are required.
    pub portable: bool,
}

/// Diagnostic payload emitted inside Stage 4 tool responses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDiagnostic {
    /// File or artifact label.
    pub file: String,
    /// Optional Decl error/warning code.
    pub code: Option<String>,
    /// Optional constraint/diagnostic ID.
    pub id: Option<String>,
    /// Diagnostic severity.
    pub severity: IrSeverity,
    /// Diagnostic message.
    pub message: String,
    /// Normalized Decl value path.
    pub path: String,
    /// Optional 1-based source location.
    pub location: Option<IrLocation>,
    /// Optional traced runtime assertion node ID (`assert:...`).
    pub rule_node_id: Option<String>,
}

/// Structured tool invocation result returned by [`AgentWorkspace::call_tool_core`].
#[derive(Debug, Clone, PartialEq)]
pub struct AgentToolResult {
    /// Whether tool dispatch failed with an error (`AUTH_*`, `TOOL_NOT_FOUND`, etc.).
    pub is_error: bool,
    /// Canonical or normalized tool label recorded for this invocation.
    pub tool: String,
    /// Lossless [`CoreValue`] structured payload.
    pub content_core: CoreValue,
    /// Canonical single-line JSON serialization of `content_core`.
    pub content_json: String,
}

/// Canonical model vs compiled schema registration kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegisteredModelKind {
    Model,
    Schema,
}

impl RegisteredModelKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Schema => "schema",
        }
    }
}

/// Input accepted by [`AgentWorkspace::register_model`].
pub enum ModelRegistrationInput<'a> {
    /// Already compiled Stage 1 model.
    Compiled(&'a CompiledModel),
    /// In-memory validated `decl-ir/v1` envelope.
    Envelope(&'a IrEnvelope),
    /// Raw `decl-ir/v1` JSON string.
    Json(&'a str),
}

impl<'a> From<&'a CompiledModel> for ModelRegistrationInput<'a> {
    fn from(v: &'a CompiledModel) -> Self {
        Self::Compiled(v)
    }
}

impl<'a> From<&'a IrEnvelope> for ModelRegistrationInput<'a> {
    fn from(v: &'a IrEnvelope) -> Self {
        Self::Envelope(v)
    }
}

impl<'a> From<&'a str> for ModelRegistrationInput<'a> {
    fn from(v: &'a str) -> Self {
        Self::Json(v)
    }
}

/// Input accepted by [`AgentWorkspace::register_schema`].
pub enum SchemaRegistrationInput<'a> {
    /// Compiled Stage 2 builder schema.
    Compiled(&'a CompiledSchema),
    /// Raw Draft 2020-12 JSON Schema encoded as [`CoreValue::Object`].
    JsonSchema(&'a CoreValue),
}

impl<'a> From<&'a CompiledSchema> for SchemaRegistrationInput<'a> {
    fn from(v: &'a CompiledSchema) -> Self {
        Self::Compiled(v)
    }
}

impl<'a> From<&'a CoreValue> for SchemaRegistrationInput<'a> {
    fn from(v: &'a CoreValue) -> Self {
        Self::JsonSchema(v)
    }
}

/// Input accepted by [`AgentWorkspace::register_transition`].
pub enum TransitionRegistrationInput<'a> {
    /// Compiled Stage 3 state transition contract.
    Compiled(&'a CompiledTransition),
    /// In-memory `decl-transition/v1` envelope.
    Envelope(&'a TransitionIrEnvelope),
    /// Raw `decl-transition/v1` JSON string.
    Json(&'a str),
}

impl<'a> From<&'a CompiledTransition> for TransitionRegistrationInput<'a> {
    fn from(v: &'a CompiledTransition) -> Self {
        Self::Compiled(v)
    }
}

impl<'a> From<&'a TransitionIrEnvelope> for TransitionRegistrationInput<'a> {
    fn from(v: &'a TransitionIrEnvelope) -> Self {
        Self::Envelope(v)
    }
}

impl<'a> From<&'a str> for TransitionRegistrationInput<'a> {
    fn from(v: &'a str) -> Self {
        Self::Json(v)
    }
}

// ---------------- small pure helpers ----------------

fn zero_hash() -> String {
    "0".repeat(64)
}

/// Compute lowercase hexadecimal SHA-256 digest of a slice of strings concatenated together.
pub fn sha256_hex(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
    }
    let bytes = h.finalize();
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn dedupe_sorted(items: &[String]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for it in items {
        set.insert(it.clone());
    }
    set.into_iter().collect()
}

fn canonical_sort_core_value(v: &CoreValue) -> CoreValue {
    match v {
        CoreValue::Array(items) => {
            CoreValue::Array(items.iter().map(canonical_sort_core_value).collect())
        }
        CoreValue::Object(entries) => {
            let mut sorted: Vec<(String, CoreValue)> = entries
                .iter()
                .map(|(k, val)| (k.clone(), canonical_sort_core_value(val)))
                .collect();
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            CoreValue::Object(sorted)
        }
        other => other.clone(),
    }
}

fn core_value_has_int_precision_loss(v: &CoreValue) -> bool {
    match v {
        CoreValue::Int(b) => i128::try_from(b)
            .map(|n| !(JS_SAFE_INT_MIN..=JS_SAFE_INT_MAX).contains(&n))
            .unwrap_or(true),
        CoreValue::Array(items) => items.iter().any(core_value_has_int_precision_loss),
        CoreValue::Object(entries) => entries
            .iter()
            .any(|(_, val)| core_value_has_int_precision_loss(val)),
        _ => false,
    }
}

fn core_obj_get<'a>(obj: &'a CoreValue, key: &str) -> Option<&'a CoreValue> {
    let CoreValue::Object(entries) = obj else {
        return None;
    };
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn core_obj_to_map(obj: &CoreValue) -> IndexMap<String, &CoreValue> {
    let mut out = IndexMap::new();
    if let CoreValue::Object(entries) = obj {
        for (k, v) in entries {
            out.insert(k.clone(), v);
        }
    }
    out
}

// ---------------- canonical fragment encoders for rule delta analysis ----------------

fn enc_scalar_frag(s: &IrScalar) -> String {
    match s {
        IrScalar::Null => r#"{"k":"null"}"#.to_string(),
        IrScalar::Bool(b) => {
            format!(
                r#"{{"k":"bool","v":{}}}"#,
                if *b { "true" } else { "false" }
            )
        }
        IrScalar::Int(v) => format!(r#"{{"k":"int","v":{}}}"#, json_str(v)),
        IrScalar::Float(v) => format!(r#"{{"k":"float","v":{}}}"#, json_str(v)),
        IrScalar::Str(v) => format!(r#"{{"k":"string","v":{}}}"#, json_str(v)),
    }
}

fn enc_bound_frag(b: &IrBound) -> String {
    match b {
        IrBound::Const(name) => format!(r#"{{"k":"const","name":{}}}"#, json_str(name)),
        IrBound::Int(v) => format!(r#"{{"k":"int","v":{}}}"#, json_str(v)),
        IrBound::Float(v) => format!(r#"{{"k":"float","v":{}}}"#, json_str(v)),
    }
}

fn enc_template_frag(parts: &[IrTemplatePart]) -> String {
    let inner: Vec<String> = parts
        .iter()
        .map(|p| match p {
            IrTemplatePart::Text(v) => format!(r#"{{"k":"text","v":{}}}"#, json_str(v)),
            IrTemplatePart::Expr(expr) => {
                format!(r#"{{"k":"expr","expr":{}}}"#, enc_expr_frag(expr))
            }
        })
        .collect();
    format!("[{}]", inner.join(","))
}

fn enc_tail_frag(t: &IrElseTail) -> String {
    match t {
        IrElseTail::Inline { severity, template } => format!(
            r#"{{"t":"inline","severity":{},"template":{}}}"#,
            json_str(severity.as_str()),
            enc_template_frag(template)
        ),
        IrElseTail::Ref { name, args } => {
            let args_s: Vec<String> = args.iter().map(enc_expr_frag).collect();
            format!(
                r#"{{"t":"ref","name":{},"args":[{}]}}"#,
                json_str(name),
                args_s.join(",")
            )
        }
    }
}

fn enc_clauses_frag(clauses: &[crate::ir::IrForClause]) -> String {
    let cs: Vec<String> = clauses
        .iter()
        .map(|c| {
            let fs: Vec<String> = c.filters.iter().map(enc_expr_frag).collect();
            format!(
                r#"{{"v":{},"iter":{},"filters":[{}]}}"#,
                json_str(&c.v),
                enc_expr_frag(&c.iter),
                fs.join(",")
            )
        })
        .collect();
    format!("[{}]", cs.join(","))
}

fn enc_expr_frag(x: &IrExpr) -> String {
    use crate::ir::{IrArrItem, IrMatchArm, IrObjEntry};
    match x {
        IrExpr::Lit(value) => format!(r#"{{"e":"lit","value":{}}}"#, enc_scalar_frag(value)),
        IrExpr::Quantity { num, unit } => format!(
            r#"{{"e":"quantity","num":{},"unit":{}}}"#,
            json_str(num),
            json_str(unit)
        ),
        IrExpr::Template(parts) => {
            format!(r#"{{"e":"template","parts":{}}}"#, enc_template_frag(parts))
        }
        IrExpr::Name(name) => format!(r#"{{"e":"name","name":{}}}"#, json_str(name)),
        IrExpr::Ctx(name) => format!(r#"{{"e":"ctx","name":{}}}"#, json_str(name)),
        IrExpr::Referrers { ty, member } => format!(
            r#"{{"e":"referrers","type":{},"member":{}}}"#,
            json_str(ty),
            json_str(member)
        ),
        IrExpr::Obj(entries) => {
            let es: Vec<String> = entries
                .iter()
                .map(|en| match en {
                    IrObjEntry::Spread(expr) => {
                        format!(r#"{{"kind":"spread","expr":{}}}"#, enc_expr_frag(expr))
                    }
                    IrObjEntry::Kv { key, val } => format!(
                        r#"{{"kind":"kv","key":{},"val":{}}}"#,
                        json_str(key),
                        enc_expr_frag(val)
                    ),
                })
                .collect();
            format!(r#"{{"e":"obj","entries":[{}]}}"#, es.join(","))
        }
        IrExpr::Arr(items) => {
            let its: Vec<String> = items
                .iter()
                .map(|IrArrItem { spread, expr }| {
                    format!(
                        r#"{{"spread":{},"expr":{}}}"#,
                        if *spread { "true" } else { "false" },
                        enc_expr_frag(expr)
                    )
                })
                .collect();
            format!(r#"{{"e":"arr","items":[{}]}}"#, its.join(","))
        }
        IrExpr::Comp { head, clauses } => format!(
            r#"{{"e":"comp","head":{},"clauses":{}}}"#,
            enc_expr_frag(head),
            enc_clauses_frag(clauses)
        ),
        IrExpr::MapComp { key, val, clauses } => format!(
            r#"{{"e":"mapcomp","key":{},"val":{},"clauses":{}}}"#,
            enc_expr_frag(key),
            enc_expr_frag(val),
            enc_clauses_frag(clauses)
        ),
        IrExpr::Bin { op, l, r } => format!(
            r#"{{"e":"bin","op":{},"l":{},"r":{}}}"#,
            json_str(op),
            enc_expr_frag(l),
            enc_expr_frag(r)
        ),
        IrExpr::Un { op, x } => format!(
            r#"{{"e":"un","op":{},"x":{}}}"#,
            json_str(op),
            enc_expr_frag(x)
        ),
        IrExpr::If { c, t, f } => format!(
            r#"{{"e":"if","c":{},"t":{},"f":{}}}"#,
            enc_expr_frag(c),
            enc_expr_frag(t),
            enc_expr_frag(f)
        ),
        IrExpr::Lambda { params, body } => {
            let ps: Vec<String> = params.iter().map(|p| json_str(p)).collect();
            format!(
                r#"{{"e":"lambda","params":[{}],"body":{}}}"#,
                ps.join(","),
                enc_expr_frag(body)
            )
        }
        IrExpr::Call { fun, args } => {
            let args_s: Vec<String> = args.iter().map(enc_expr_frag).collect();
            format!(
                r#"{{"e":"call","fn":{},"args":[{}]}}"#,
                enc_expr_frag(fun),
                args_s.join(",")
            )
        }
        IrExpr::Member { x, name, safe } => {
            let safe_s = if *safe { r#","safe":true"# } else { "" };
            format!(
                r#"{{"e":"member","x":{},"name":{}{safe_s}}}"#,
                enc_expr_frag(x),
                json_str(name)
            )
        }
        IrExpr::Index { x, i } => format!(
            r#"{{"e":"index","x":{},"i":{}}}"#,
            enc_expr_frag(x),
            enc_expr_frag(i)
        ),
        IrExpr::With { base, patch } => format!(
            r#"{{"e":"with","base":{},"patch":{}}}"#,
            enc_expr_frag(base),
            enc_expr_frag(patch)
        ),
        IrExpr::Pattern(re) => format!(r#"{{"e":"pattern","re":{}}}"#, json_str(re)),
        IrExpr::Match { subject, arms } => {
            let arms_s: Vec<String> = arms
                .iter()
                .map(|IrMatchArm { v, ty, body }| {
                    let ty_s = match ty {
                        Some(t) => format!(r#","type":{}"#, enc_type_frag(t)),
                        None => String::new(),
                    };
                    format!(
                        r#"{{"v":{}{ty_s},"body":{}}}"#,
                        json_str(v),
                        enc_expr_frag(body)
                    )
                })
                .collect();
            format!(
                r#"{{"e":"match","subject":{},"arms":[{}]}}"#,
                enc_expr_frag(subject),
                arms_s.join(",")
            )
        }
    }
}

fn enc_member_frag(mem: &IrMember) -> String {
    match &mem.body {
        IrMemberBody::Required { name, ty } => format!(
            r#"{{"m":"required","name":{},"type":{}}}"#,
            json_str(name),
            enc_type_frag(ty)
        ),
        IrMemberBody::Optional { name, ty } => format!(
            r#"{{"m":"optional","name":{},"type":{}}}"#,
            json_str(name),
            enc_type_frag(ty)
        ),
        IrMemberBody::Defaulted { name, ty, expr } => format!(
            r#"{{"m":"defaulted","name":{},"type":{},"expr":{}}}"#,
            json_str(name),
            enc_type_frag(ty),
            enc_expr_frag(expr)
        ),
        IrMemberBody::Derived { name, ty, expr } => {
            let ty_s = match ty {
                Some(t) => format!(r#","type":{}"#, enc_type_frag(t)),
                None => String::new(),
            };
            format!(
                r#"{{"m":"derived","name":{}{ty_s},"expr":{}}}"#,
                json_str(name),
                enc_expr_frag(expr)
            )
        }
        IrMemberBody::Hidden { name, ty, expr } => {
            let ty_s = match ty {
                Some(t) => format!(r#","type":{}"#, enc_type_frag(t)),
                None => String::new(),
            };
            format!(
                r#"{{"m":"hidden","name":{}{ty_s},"expr":{}}}"#,
                json_str(name),
                enc_expr_frag(expr)
            )
        }
        IrMemberBody::Context { variable, ty } => format!(
            r#"{{"m":"context","variable":{},"type":{}}}"#,
            json_str(variable),
            enc_type_frag(ty)
        ),
        IrMemberBody::Assert { name, cond, tail } => {
            let tail_s = match tail {
                Some(t) => format!(r#","tail":{}"#, enc_tail_frag(t)),
                None => String::new(),
            };
            format!(
                r#"{{"m":"assert","name":{},"cond":{}{tail_s}}}"#,
                json_str(name),
                enc_expr_frag(cond)
            )
        }
        IrMemberBody::When { cond, body } => {
            let bs: Vec<String> = body.iter().map(enc_member_frag).collect();
            format!(
                r#"{{"m":"when","cond":{},"body":[{}]}}"#,
                enc_expr_frag(cond),
                bs.join(",")
            )
        }
    }
}

fn enc_type_frag(t: &IrType) -> String {
    match t {
        IrType::Prim(name) => format!(r#"{{"k":"prim","name":{}}}"#, json_str(name)),
        IrType::Lit(value) => format!(r#"{{"k":"lit","value":{}}}"#, enc_scalar_frag(value)),
        IrType::Range { lo, hi, excl } => format!(
            r#"{{"k":"range","lo":{},"hi":{},"excl":{}}}"#,
            enc_bound_frag(lo),
            enc_bound_frag(hi),
            if *excl { "true" } else { "false" }
        ),
        IrType::Pattern(re) => format!(r#"{{"k":"pattern","re":{}}}"#, json_str(re)),
        IrType::Record { members, open } => {
            let ms: Vec<String> = members.iter().map(enc_member_frag).collect();
            format!(
                r#"{{"k":"record","members":[{}],"open":{}}}"#,
                ms.join(","),
                if *open { "true" } else { "false" }
            )
        }
        IrType::Map { key, val } => format!(
            r#"{{"k":"map","key":{},"val":{}}}"#,
            enc_type_frag(key),
            enc_type_frag(val)
        ),
        IrType::Array { elem, lo, hi, excl } => {
            let lo_s = lo
                .as_ref()
                .map(|b| format!(r#","lo":{}"#, enc_bound_frag(b)))
                .unwrap_or_default();
            let hi_s = hi
                .as_ref()
                .map(|b| format!(r#","hi":{}"#, enc_bound_frag(b)))
                .unwrap_or_default();
            let excl_s = if *excl { r#","excl":true"# } else { "" };
            format!(
                r#"{{"k":"array","elem":{}{lo_s}{hi_s}{excl_s}}}"#,
                enc_type_frag(elem)
            )
        }
        IrType::Union(arms) => {
            let as_s: Vec<String> = arms.iter().map(enc_type_frag).collect();
            format!(r#"{{"k":"union","arms":[{}]}}"#, as_s.join(","))
        }
        IrType::Isect(arms) => {
            let as_s: Vec<String> = arms.iter().map(enc_type_frag).collect();
            format!(r#"{{"k":"isect","arms":[{}]}}"#, as_s.join(","))
        }
        IrType::Func { params, ret } => {
            let ps: Vec<String> = params.iter().map(enc_type_frag).collect();
            format!(
                r#"{{"k":"func","params":[{}],"ret":{}}}"#,
                ps.join(","),
                enc_type_frag(ret)
            )
        }
        IrType::Named {
            name,
            args,
            preds,
            ext,
        } => {
            let as_s: Vec<String> = args.iter().map(enc_type_frag).collect();
            let preds_s = if preds.is_empty() {
                String::new()
            } else {
                let ps: Vec<String> = preds.iter().map(enc_expr_frag).collect();
                format!(r#","preds":[{}]"#, ps.join(","))
            };
            let ext_s = ext
                .as_ref()
                .map(|e| format!(r#","ext":{}"#, enc_type_frag(e)))
                .unwrap_or_default();
            format!(
                r#"{{"k":"named","name":{},"args":[{}]{preds_s}{ext_s}}}"#,
                json_str(name),
                as_s.join(",")
            )
        }
    }
}

fn sev_rank(s: IrSeverity) -> u8 {
    match s {
        IrSeverity::Error => 3,
        IrSeverity::Warn => 2,
        IrSeverity::Info => 1,
    }
}

fn expr_contains_conjunct(haystack: &IrExpr, needle_canon: &str) -> bool {
    if enc_expr_frag(haystack) == needle_canon {
        return true;
    }
    if let IrExpr::Bin { op, l, r } = haystack {
        if op == "&&" {
            return expr_contains_conjunct(l, needle_canon)
                || expr_contains_conjunct(r, needle_canon);
        }
    }
    false
}

fn resolve_tail_severity(
    tail: Option<&IrElseTail>,
    diag_sev: &HashMap<String, IrSeverity>,
) -> IrSeverity {
    match tail {
        None => IrSeverity::Error,
        Some(IrElseTail::Inline { severity, .. }) => *severity,
        Some(IrElseTail::Ref { name, .. }) => {
            diag_sev.get(name).copied().unwrap_or(IrSeverity::Error)
        }
    }
}

#[derive(Clone)]
struct ExtractedConstraint {
    cond: IrExpr,
    cond_json: String,
    severity: IrSeverity,
}

#[derive(Default)]
struct ExtractedModelFacts {
    constraints: HashMap<String, ExtractedConstraint>,
    closed_records: HashSet<String>,
    open_records: HashSet<String>,
}

fn extract_facts_from_members(
    members: &[IrMember],
    scope_path: &str,
    diag_sev: &HashMap<String, IrSeverity>,
    out: &mut ExtractedModelFacts,
) {
    for mem in members {
        match &mem.body {
            IrMemberBody::Required { name, ty }
            | IrMemberBody::Optional { name, ty }
            | IrMemberBody::Defaulted { name, ty, .. } => {
                extract_facts_from_type(ty, &format!("{scope_path}.{name}"), diag_sev, out);
            }
            IrMemberBody::Derived { name, ty, .. } | IrMemberBody::Hidden { name, ty, .. } => {
                if let Some(t) = ty {
                    extract_facts_from_type(t, &format!("{scope_path}.{name}"), diag_sev, out);
                }
            }
            IrMemberBody::Context { .. } => {}
            IrMemberBody::Assert { name, cond, tail } => {
                let id = format!("{scope_path}#assert:{name}");
                out.constraints.insert(
                    id,
                    ExtractedConstraint {
                        cond: cond.clone(),
                        cond_json: enc_expr_frag(cond),
                        severity: resolve_tail_severity(tail.as_ref(), diag_sev),
                    },
                );
            }
            IrMemberBody::When { cond, body } => {
                let cond_canon = enc_expr_frag(cond);
                let when_id = format!("{scope_path}#when:{cond_canon}");
                out.constraints.insert(
                    when_id,
                    ExtractedConstraint {
                        cond: cond.clone(),
                        cond_json: cond_canon.clone(),
                        severity: IrSeverity::Error,
                    },
                );
                extract_facts_from_members(
                    body,
                    &format!("{scope_path}@when({cond_canon})"),
                    diag_sev,
                    out,
                );
            }
        }
    }
}

fn extract_facts_from_type(
    ty: &IrType,
    scope_path: &str,
    diag_sev: &HashMap<String, IrSeverity>,
    out: &mut ExtractedModelFacts,
) {
    match ty {
        IrType::Record { members, open } => {
            if *open {
                out.open_records.insert(scope_path.to_string());
            } else {
                out.closed_records.insert(scope_path.to_string());
            }
            extract_facts_from_members(members, scope_path, diag_sev, out);
        }
        IrType::Array { elem, .. } => {
            extract_facts_from_type(elem, &format!("{scope_path}[]"), diag_sev, out);
        }
        IrType::Map { key, val } => {
            extract_facts_from_type(key, &format!("{scope_path}<key>"), diag_sev, out);
            extract_facts_from_type(val, &format!("{scope_path}<val>"), diag_sev, out);
        }
        IrType::Union(arms) => {
            for (i, arm) in arms.iter().enumerate() {
                extract_facts_from_type(arm, &format!("{scope_path}[union:{i}]"), diag_sev, out);
            }
        }
        IrType::Isect(arms) => {
            for (i, arm) in arms.iter().enumerate() {
                extract_facts_from_type(arm, &format!("{scope_path}[isect:{i}]"), diag_sev, out);
            }
        }
        IrType::Func { params, ret } => {
            for (i, p) in params.iter().enumerate() {
                extract_facts_from_type(p, &format!("{scope_path}(arg{i})"), diag_sev, out);
            }
            extract_facts_from_type(ret, &format!("{scope_path}(ret)"), diag_sev, out);
        }
        IrType::Named {
            args, preds, ext, ..
        } => {
            for (i, a) in args.iter().enumerate() {
                extract_facts_from_type(a, &format!("{scope_path}<arg{i}>"), diag_sev, out);
            }
            for p in preds {
                let p_canon = enc_expr_frag(p);
                let p_id = format!("{scope_path}#pred:{p_canon}");
                out.constraints.insert(
                    p_id,
                    ExtractedConstraint {
                        cond: p.clone(),
                        cond_json: p_canon,
                        severity: IrSeverity::Error,
                    },
                );
            }
            if let Some(e) = ext {
                extract_facts_from_type(e, scope_path, diag_sev, out);
            }
        }
        IrType::Prim(_) | IrType::Lit(_) | IrType::Range { .. } | IrType::Pattern(_) => {}
    }
}

fn collect_model_facts(env: &IrEnvelope) -> ExtractedModelFacts {
    let mut diag_sev = HashMap::new();
    for m in &env.modules {
        for decl in &m.declarations {
            if let IrDeclBody::Diagnostic { name, severity, .. } = &decl.body {
                diag_sev.insert(format!("{}:{name}", m.id), *severity);
                diag_sev.entry(name.clone()).or_insert(*severity);
            }
        }
    }
    let mut out = ExtractedModelFacts::default();
    for m in &env.modules {
        for decl in &m.declarations {
            match &decl.body {
                IrDeclBody::Type { name, ty, tail, .. } => {
                    let scope = format!("{}:type:{name}", m.id);
                    extract_facts_from_type(ty, &scope, &diag_sev, &mut out);
                    if tail.is_some() {
                        let id = format!("{}:type:{name}#tail", m.id);
                        let sev = resolve_tail_severity(tail.as_ref(), &diag_sev);
                        out.constraints.insert(
                            id,
                            ExtractedConstraint {
                                cond: IrExpr::Lit(IrScalar::Bool(true)),
                                cond_json: r#"{"e":"lit","value":{"k":"bool","v":true}}"#
                                    .to_string(),
                                severity: sev,
                            },
                        );
                    }
                }
                IrDeclBody::Input { name, ty, .. } => {
                    extract_facts_from_type(
                        ty,
                        &format!("{}:input:{name}", m.id),
                        &diag_sev,
                        &mut out,
                    );
                }
                IrDeclBody::Output { name, ty, .. } => {
                    extract_facts_from_type(
                        ty,
                        &format!("{}:output:{name}", m.id),
                        &diag_sev,
                        &mut out,
                    );
                }
                _ => {}
            }
        }
    }
    out
}

fn compare_constraint_maps(
    prev_map: &HashMap<String, ExtractedConstraint>,
    next_map: &HashMap<String, ExtractedConstraint>,
    delta: &mut RuleDelta,
) {
    let mut all_keys: Vec<String> = prev_map.keys().chain(next_map.keys()).cloned().collect();
    all_keys = dedupe_sorted(&all_keys);
    for id in all_keys {
        match (prev_map.get(&id), next_map.get(&id)) {
            (Some(_), None) => delta.removed_constraints.push(id),
            (None, Some(_)) => delta.added_constraints.push(id),
            (Some(prev), Some(next)) => {
                if sev_rank(next.severity) < sev_rank(prev.severity) {
                    delta.downgraded_severities.push(SeverityDowngrade {
                        id: id.clone(),
                        from: prev.severity,
                        to: next.severity,
                    });
                }
                if prev.cond_json != next.cond_json {
                    if expr_contains_conjunct(&next.cond, &prev.cond_json) {
                        delta.added_constraints.push(format!("{id}[conjunct]"));
                    } else {
                        delta.removed_constraints.push(format!("{id}[modified]"));
                    }
                }
            }
            (None, None) => {}
        }
    }
}

fn empty_rule_delta() -> RuleDelta {
    RuleDelta {
        rule_weakened: false,
        reasons: Vec::new(),
        added_constraints: Vec::new(),
        removed_constraints: Vec::new(),
        downgraded_severities: Vec::new(),
        loosened_frames: Vec::new(),
        removed_identities: Vec::new(),
        added_extensions: Vec::new(),
    }
}

fn finalize_rule_delta(delta: RuleDelta) -> RuleDelta {
    let reasons = dedupe_sorted(&delta.reasons);
    let added_constraints = dedupe_sorted(&delta.added_constraints);
    let removed_constraints = dedupe_sorted(&delta.removed_constraints);
    let mut dow_seen = HashSet::new();
    let mut downgraded_severities: Vec<SeverityDowngrade> = delta
        .downgraded_severities
        .into_iter()
        .filter(|d| dow_seen.insert(format!("{}\0{}\0{}", d.id, d.from.as_str(), d.to.as_str())))
        .collect();
    downgraded_severities.sort_by(|a, b| a.id.cmp(&b.id));
    let loosened_frames = dedupe_sorted(&delta.loosened_frames);
    let removed_identities = dedupe_sorted(&delta.removed_identities);
    let added_extensions = dedupe_sorted(&delta.added_extensions);
    let rule_weakened = !reasons.is_empty()
        || !removed_constraints.is_empty()
        || !downgraded_severities.is_empty()
        || !loosened_frames.is_empty()
        || !removed_identities.is_empty()
        || !added_extensions.is_empty();
    RuleDelta {
        rule_weakened,
        reasons,
        added_constraints,
        removed_constraints,
        downgraded_severities,
        loosened_frames,
        removed_identities,
        added_extensions,
    }
}

/// Compare two `decl-ir/v1` envelopes and detect any structural or semantic rule weakening.
pub fn compute_model_rule_delta(prev: &IrEnvelope, next: &IrEnvelope) -> RuleDelta {
    let mut delta = empty_rule_delta();

    let prev_ext: HashSet<&str> = prev.extensions.iter().map(String::as_str).collect();
    for ext in &next.extensions {
        if !prev_ext.contains(ext.as_str()) {
            delta.added_extensions.push(ext.clone());
        }
    }
    if !delta.added_extensions.is_empty() {
        let joined = dedupe_sorted(&delta.added_extensions).join(", ");
        delta
            .reasons
            .push(format!("added non-portable extensions: {joined}"));
    }

    let prev_facts = collect_model_facts(prev);
    let next_facts = collect_model_facts(next);

    for m in &prev.modules {
        for decl in &m.declarations {
            if let IrDeclBody::Diagnostic { name, severity, .. } = &decl.body {
                let key = format!("{}:{name}", m.id);
                if let Some(next_mod) = next.modules.iter().find(|nm| nm.id == m.id) {
                    if let Some(next_decl) = next_mod.declarations.iter().find(|nd| {
                        matches!(&nd.body, IrDeclBody::Diagnostic { name: nn, .. } if nn == name)
                    }) {
                        if let IrDeclBody::Diagnostic {
                            severity: next_sev, ..
                        } = &next_decl.body
                        {
                            if sev_rank(*next_sev) < sev_rank(*severity) {
                                delta.downgraded_severities.push(SeverityDowngrade {
                                    id: format!("diagnostic:{key}"),
                                    from: *severity,
                                    to: *next_sev,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    compare_constraint_maps(&prev_facts.constraints, &next_facts.constraints, &mut delta);

    for closed_path in &prev_facts.closed_records {
        if next_facts.open_records.contains(closed_path) {
            delta
                .reasons
                .push(format!("opened closed record at {closed_path}"));
        }
    }

    let prev_comp = compile_model(
        prev,
        &CompileOptions {
            allow_extensions: prev.extensions.clone(),
        },
    );
    let next_comp = compile_model(
        next,
        &CompileOptions {
            allow_extensions: next.extensions.clone(),
        },
    );
    if let (true, Some(pm), true, Some(nm)) = (
        prev_comp.ok,
        prev_comp.model.as_ref(),
        next_comp.ok,
        next_comp.model.as_ref(),
    ) {
        let prev_env = pm.linked_entry_env();
        let next_env = nm.linked_entry_env();

        for (name, def) in prev_env.type_asts.borrow().iter() {
            if !def.params.is_empty() {
                continue;
            }
            if !next_env.type_asts.borrow().contains_key(name) {
                delta
                    .reasons
                    .push(format!("removed declaration: type {name}"));
                continue;
            }
            let named_ast = TypeAst::Named {
                name: name.clone(),
                args: Vec::new(),
                preds: None,
                ext: None,
                loc: None,
            };
            if let (Ok(prev_rt), Ok(next_rt)) = (
                prev_env.resolve(&named_ast, None),
                next_env.resolve(&named_ast, None),
            ) {
                if !subsumes(next_env, &next_rt, &prev_rt) {
                    delta.reasons.push(format!("widened type: type {name}"));
                }
            }
        }

        for (name, (prev_ast, _)) in prev_env.inputs.borrow().iter() {
            let next_inp_ast = next_env.inputs.borrow().get(name).map(|(a, _)| a.clone());
            let Some(next_ast) = next_inp_ast else {
                delta
                    .reasons
                    .push(format!("removed declaration: input {name}"));
                continue;
            };
            if let (Ok(prev_rt), Ok(next_rt)) = (
                prev_env.resolve(prev_ast, None),
                next_env.resolve(&next_ast, None),
            ) {
                if !subsumes(next_env, &next_rt, &prev_rt) {
                    delta.reasons.push(format!("widened type: input {name}"));
                }
            }
        }
    }

    finalize_rule_delta(delta)
}

fn merge_rule_delta_into(target: &mut RuleDelta, src: RuleDelta, prefix: Option<&str>) {
    let tag = |s: String| match prefix {
        Some(p) => format!("{p}:{s}"),
        None => s,
    };
    for r in src.reasons {
        target.reasons.push(tag(r));
    }
    for c in src.added_constraints {
        target.added_constraints.push(tag(c));
    }
    for c in src.removed_constraints {
        target.removed_constraints.push(tag(c));
    }
    for d in src.downgraded_severities {
        target.downgraded_severities.push(SeverityDowngrade {
            id: tag(d.id),
            from: d.from,
            to: d.to,
        });
    }
    target.loosened_frames.extend(src.loosened_frames);
    target.removed_identities.extend(src.removed_identities);
    target.added_extensions.extend(src.added_extensions);
}

fn enc_identity_key(id: &TransitionIdentity) -> String {
    let keys: Vec<String> = id.key.iter().map(|k| json_str(k)).collect();
    let sep = match &id.separator {
        Some(s) => format!(r#","separator":{}"#, json_str(s)),
        None => String::new(),
    };
    format!(
        r#"{{"type":{},"key":[{}],"scope":{}{sep}}}"#,
        json_str(&id.entity_type),
        keys.join(","),
        json_str(id.scope.as_str())
    )
}

fn extract_diag_sev_from_decls(decls: &[IrDecl]) -> HashMap<String, IrSeverity> {
    let mut map = HashMap::new();
    for d in decls {
        if let IrDeclBody::Diagnostic { name, severity, .. } = &d.body {
            map.insert(name.clone(), *severity);
        }
    }
    map
}

fn invariant_severity(
    inv: &TransitionEntityInvariant,
    diag_sev: &HashMap<String, IrSeverity>,
) -> IrSeverity {
    let (sev_opt, tail_opt) = match inv {
        TransitionEntityInvariant::Immutable { severity, tail, .. }
        | TransitionEntityInvariant::Monotonic { severity, tail, .. }
        | TransitionEntityInvariant::OnMatched { severity, tail, .. }
        | TransitionEntityInvariant::OnAdded { severity, tail, .. }
        | TransitionEntityInvariant::OnRemoved { severity, tail, .. } => (*severity, tail.as_ref()),
    };
    sev_opt.unwrap_or_else(|| resolve_tail_severity(tail_opt, diag_sev))
}

fn compare_frame_policy(
    tr_name: &str,
    prev_frame: Option<&TransitionFrame>,
    next_frame: Option<&TransitionFrame>,
    delta: &mut RuleDelta,
) {
    let Some(prev_f) = prev_frame else { return };
    let Some(next_f) = next_frame else {
        delta
            .loosened_frames
            .push(format!("{tr_name}:removed_frame"));
        return;
    };
    if prev_f.default_policy == FrameDefaultPolicy::PreserveUnmentioned
        && next_f.default_policy == FrameDefaultPolicy::AllowAll
    {
        delta
            .loosened_frames
            .push(format!("{tr_name}:default_allow_all"));
    }

    let mut prev_mut: HashMap<&str, (Option<String>, Option<HashSet<&str>>)> = HashMap::new();
    if let Some(list) = &prev_f.mutable_entities {
        for r in list {
            prev_mut.insert(
                r.entity_type.as_str(),
                (
                    r.keys_expr.as_ref().map(enc_expr_frag),
                    r.fields
                        .as_ref()
                        .map(|fs| fs.iter().map(String::as_str).collect()),
                ),
            );
        }
    }
    let mut next_mut: HashMap<&str, (Option<String>, Option<HashSet<&str>>)> = HashMap::new();
    if let Some(list) = &next_f.mutable_entities {
        for r in list {
            next_mut.insert(
                r.entity_type.as_str(),
                (
                    r.keys_expr.as_ref().map(enc_expr_frag),
                    r.fields
                        .as_ref()
                        .map(|fs| fs.iter().map(String::as_str).collect()),
                ),
            );
        }
    }

    for (ent_type, (next_keys, next_fields)) in next_mut {
        let Some((prev_keys, prev_fields)) = prev_mut.get(ent_type) else {
            delta
                .loosened_frames
                .push(format!("{tr_name}:mutable_entities:{ent_type}"));
            continue;
        };
        if prev_keys.is_some() && next_keys != *prev_keys {
            delta
                .loosened_frames
                .push(format!("{tr_name}:mutable_entities:{ent_type}:keys"));
        }
        if let Some(pf) = prev_fields {
            match next_fields {
                None => delta
                    .loosened_frames
                    .push(format!("{tr_name}:mutable_entities:{ent_type}:fields")),
                Some(nf) => {
                    for f in nf {
                        if !pf.contains(f) {
                            delta
                                .loosened_frames
                                .push(format!("{tr_name}:mutable_entities:{ent_type}:field:{f}"));
                        }
                    }
                }
            }
        }
    }

    let prev_allow_add: HashSet<&str> = prev_f
        .allow_add
        .iter()
        .flatten()
        .map(String::as_str)
        .collect();
    for t in next_f.allow_add.iter().flatten() {
        if !prev_allow_add.contains(t.as_str()) {
            delta
                .loosened_frames
                .push(format!("{tr_name}:allow_add:{t}"));
        }
    }
    let prev_allow_remove: HashSet<&str> = prev_f
        .allow_remove
        .iter()
        .flatten()
        .map(String::as_str)
        .collect();
    for t in next_f.allow_remove.iter().flatten() {
        if !prev_allow_remove.contains(t.as_str()) {
            delta
                .loosened_frames
                .push(format!("{tr_name}:allow_remove:{t}"));
        }
    }
    let next_forbid_add: HashSet<&str> = next_f
        .forbid_add
        .iter()
        .flatten()
        .map(String::as_str)
        .collect();
    for t in prev_f.forbid_add.iter().flatten() {
        if !next_forbid_add.contains(t.as_str()) {
            delta
                .loosened_frames
                .push(format!("{tr_name}:forbid_add:{t}"));
        }
    }
    let next_forbid_remove: HashSet<&str> = next_f
        .forbid_remove
        .iter()
        .flatten()
        .map(String::as_str)
        .collect();
    for t in prev_f.forbid_remove.iter().flatten() {
        if !next_forbid_remove.contains(t.as_str()) {
            delta
                .loosened_frames
                .push(format!("{tr_name}:forbid_remove:{t}"));
        }
    }
}

/// Compare two `decl-transition/v1` envelopes and detect rule weakening.
pub fn compute_transition_rule_delta(
    prev: &TransitionIrEnvelope,
    next: &TransitionIrEnvelope,
) -> RuleDelta {
    let mut delta = empty_rule_delta();

    merge_rule_delta_into(
        &mut delta,
        compute_model_rule_delta(&prev.state_model, &next.state_model),
        Some("state"),
    );
    match (&prev.event_model, &next.event_model) {
        (Some(pe), Some(ne)) => {
            merge_rule_delta_into(&mut delta, compute_model_rule_delta(pe, ne), Some("event"));
        }
        (Some(_), None) => delta.reasons.push("removed event_model".to_string()),
        _ => {}
    }

    let prev_exts: HashSet<&str> = prev.extensions.iter().map(String::as_str).collect();
    for ext in &next.extensions {
        if !prev_exts.contains(ext.as_str()) {
            delta.added_extensions.push(ext.clone());
        }
    }
    if !delta.added_extensions.is_empty() {
        let joined = dedupe_sorted(&delta.added_extensions).join(", ");
        delta
            .reasons
            .push(format!("added non-portable extensions: {joined}"));
    }

    let next_id_map: HashMap<&str, &TransitionIdentity> = next
        .identities
        .iter()
        .map(|id| (id.entity_type.as_str(), id))
        .collect();
    for prev_id in &prev.identities {
        match next_id_map.get(prev_id.entity_type.as_str()) {
            Some(next_id) if enc_identity_key(prev_id) == enc_identity_key(next_id) => {}
            _ => delta.removed_identities.push(prev_id.entity_type.clone()),
        }
    }

    let prev_diag_sev = extract_diag_sev_from_decls(&prev.diagnostics);
    let next_diag_sev = extract_diag_sev_from_decls(&next.diagnostics);
    for (d_name, prev_sev) in &prev_diag_sev {
        if let Some(next_sev) = next_diag_sev.get(d_name) {
            if sev_rank(*next_sev) < sev_rank(*prev_sev) {
                delta.downgraded_severities.push(SeverityDowngrade {
                    id: format!("diagnostic:{d_name}"),
                    from: *prev_sev,
                    to: *next_sev,
                });
            }
        }
    }

    let prev_ei: HashMap<String, (&TransitionEntityInvariant, IrSeverity)> = prev
        .entity_invariants
        .iter()
        .map(|inv| {
            (
                format!("entity_invariant:{}.{}", inv.entity_type(), inv.name()),
                (inv, invariant_severity(inv, &prev_diag_sev)),
            )
        })
        .collect();
    let next_ei: HashMap<String, (&TransitionEntityInvariant, IrSeverity)> = next
        .entity_invariants
        .iter()
        .map(|inv| {
            (
                format!("entity_invariant:{}.{}", inv.entity_type(), inv.name()),
                (inv, invariant_severity(inv, &next_diag_sev)),
            )
        })
        .collect();

    let ei_keys: Vec<String> = dedupe_sorted(
        &prev_ei
            .keys()
            .chain(next_ei.keys())
            .cloned()
            .collect::<Vec<_>>(),
    );
    for key in ei_keys {
        match (prev_ei.get(&key), next_ei.get(&key)) {
            (Some(_), None) => delta.removed_constraints.push(key),
            (None, Some(_)) => delta.added_constraints.push(key),
            (Some((p_inv, p_sev)), Some((n_inv, n_sev))) => {
                if sev_rank(*n_sev) < sev_rank(*p_sev) {
                    delta.downgraded_severities.push(SeverityDowngrade {
                        id: key.clone(),
                        from: *p_sev,
                        to: *n_sev,
                    });
                }
                match (p_inv, n_inv) {
                    (
                        TransitionEntityInvariant::Immutable { fields: pf, .. },
                        TransitionEntityInvariant::Immutable { fields: nf, .. },
                    ) => {
                        let p_set: HashSet<&str> = pf.iter().map(String::as_str).collect();
                        let n_set: HashSet<&str> = nf.iter().map(String::as_str).collect();
                        if pf.iter().any(|f| !n_set.contains(f.as_str())) {
                            delta.removed_constraints.push(format!("{key}[fields]"));
                        } else if nf.iter().any(|f| !p_set.contains(f.as_str())) {
                            delta.added_constraints.push(format!("{key}[fields]"));
                        }
                    }
                    (
                        TransitionEntityInvariant::Monotonic {
                            field: pf,
                            direction: pd,
                            ..
                        },
                        TransitionEntityInvariant::Monotonic {
                            field: nf,
                            direction: nd,
                            ..
                        },
                    ) => {
                        if pf != nf || pd != nd {
                            delta.removed_constraints.push(format!("{key}[modified]"));
                        }
                    }
                    (
                        TransitionEntityInvariant::OnMatched { cond: pc, .. },
                        TransitionEntityInvariant::OnMatched { cond: nc, .. },
                    )
                    | (
                        TransitionEntityInvariant::OnAdded { cond: pc, .. },
                        TransitionEntityInvariant::OnAdded { cond: nc, .. },
                    )
                    | (
                        TransitionEntityInvariant::OnRemoved { cond: pc, .. },
                        TransitionEntityInvariant::OnRemoved { cond: nc, .. },
                    ) => {
                        let p_cond = enc_expr_frag(pc);
                        let n_cond = enc_expr_frag(nc);
                        if p_cond != n_cond {
                            if expr_contains_conjunct(nc, &p_cond) {
                                delta.added_constraints.push(format!("{key}[conjunct]"));
                            } else {
                                delta.removed_constraints.push(format!("{key}[modified]"));
                            }
                        }
                    }
                    _ => {
                        if p_inv.kind_str() != n_inv.kind_str()
                            || matches!(
                                p_inv,
                                TransitionEntityInvariant::Immutable { .. }
                                    | TransitionEntityInvariant::Monotonic { .. }
                            )
                            || matches!(
                                n_inv,
                                TransitionEntityInvariant::Immutable { .. }
                                    | TransitionEntityInvariant::Monotonic { .. }
                            )
                        {
                            delta.removed_constraints.push(format!("{key}[modified]"));
                        }
                    }
                }
            }
            (None, None) => {}
        }
    }

    let mut prev_state_facts = ExtractedModelFacts::default();
    let mut next_state_facts = ExtractedModelFacts::default();
    extract_facts_from_members(
        &prev.state_invariants,
        "state_invariant",
        &prev_diag_sev,
        &mut prev_state_facts,
    );
    extract_facts_from_members(
        &next.state_invariants,
        "state_invariant",
        &next_diag_sev,
        &mut next_state_facts,
    );
    compare_constraint_maps(
        &prev_state_facts.constraints,
        &next_state_facts.constraints,
        &mut delta,
    );

    let next_tr_map: HashMap<&str, &TransitionRule> = next
        .transitions
        .iter()
        .map(|t| (t.name.as_str(), t))
        .collect();
    for prev_tr in &prev.transitions {
        let Some(next_tr) = next_tr_map.get(prev_tr.name.as_str()) else {
            continue;
        };
        let mut pre_prev = ExtractedModelFacts::default();
        let mut pre_next = ExtractedModelFacts::default();
        extract_facts_from_members(
            &prev_tr.preconditions,
            &format!("transition:{}.pre", prev_tr.name),
            &prev_diag_sev,
            &mut pre_prev,
        );
        extract_facts_from_members(
            &next_tr.preconditions,
            &format!("transition:{}.pre", next_tr.name),
            &next_diag_sev,
            &mut pre_next,
        );
        compare_constraint_maps(&pre_prev.constraints, &pre_next.constraints, &mut delta);

        let mut post_prev = ExtractedModelFacts::default();
        let mut post_next = ExtractedModelFacts::default();
        extract_facts_from_members(
            &prev_tr.postconditions,
            &format!("transition:{}.post", prev_tr.name),
            &prev_diag_sev,
            &mut post_prev,
        );
        extract_facts_from_members(
            &next_tr.postconditions,
            &format!("transition:{}.post", next_tr.name),
            &next_diag_sev,
            &mut post_next,
        );
        compare_constraint_maps(&post_prev.constraints, &post_next.constraints, &mut delta);

        if prev_tr.event_type.is_some() && next_tr.event_type.is_none() {
            delta
                .reasons
                .push(format!("removed event_type on transition {}", prev_tr.name));
        }
        compare_frame_policy(
            &prev_tr.name,
            prev_tr.frame.as_ref(),
            next_tr.frame.as_ref(),
            &mut delta,
        );
    }

    finalize_rule_delta(delta)
}

/// Polymorphic target accepted by [`compute_rule_delta`].
pub enum RuleDeltaTarget<'a> {
    /// Model IR envelope comparison.
    Model(&'a IrEnvelope),
    /// Transition IR envelope comparison.
    Transition(&'a TransitionIrEnvelope),
}

impl<'a> From<&'a IrEnvelope> for RuleDeltaTarget<'a> {
    fn from(v: &'a IrEnvelope) -> Self {
        Self::Model(v)
    }
}

impl<'a> From<&'a TransitionIrEnvelope> for RuleDeltaTarget<'a> {
    fn from(v: &'a TransitionIrEnvelope) -> Self {
        Self::Transition(v)
    }
}

/// Dispatch [`compute_model_rule_delta`] or [`compute_transition_rule_delta`] uniformly.
pub fn compute_rule_delta<'a>(
    prev: impl Into<RuleDeltaTarget<'a>>,
    next: impl Into<RuleDeltaTarget<'a>>,
) -> Result<RuleDelta, String> {
    match (prev.into(), next.into()) {
        (RuleDeltaTarget::Model(p), RuleDeltaTarget::Model(n)) => {
            Ok(compute_model_rule_delta(p, n))
        }
        (RuleDeltaTarget::Transition(p), RuleDeltaTarget::Transition(n)) => {
            Ok(compute_transition_rule_delta(p, n))
        }
        _ => Err(
            "computeRuleDelta cannot compare a model envelope with a transition envelope"
                .to_string(),
        ),
    }
}

// ---------------- audit serialization & chain verification ----------------

fn rule_delta_to_core_value(d: &RuleDelta) -> CoreValue {
    CoreValue::Object(vec![
        ("rule_weakened".into(), CoreValue::Bool(d.rule_weakened)),
        (
            "reasons".into(),
            CoreValue::Array(d.reasons.iter().cloned().map(CoreValue::Str).collect()),
        ),
        (
            "added_constraints".into(),
            CoreValue::Array(
                d.added_constraints
                    .iter()
                    .cloned()
                    .map(CoreValue::Str)
                    .collect(),
            ),
        ),
        (
            "removed_constraints".into(),
            CoreValue::Array(
                d.removed_constraints
                    .iter()
                    .cloned()
                    .map(CoreValue::Str)
                    .collect(),
            ),
        ),
        (
            "downgraded_severities".into(),
            CoreValue::Array(
                d.downgraded_severities
                    .iter()
                    .map(|x| {
                        CoreValue::Object(vec![
                            ("id".into(), CoreValue::Str(x.id.clone())),
                            ("from".into(), CoreValue::Str(x.from.as_str().into())),
                            ("to".into(), CoreValue::Str(x.to.as_str().into())),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "loosened_frames".into(),
            CoreValue::Array(
                d.loosened_frames
                    .iter()
                    .cloned()
                    .map(CoreValue::Str)
                    .collect(),
            ),
        ),
        (
            "removed_identities".into(),
            CoreValue::Array(
                d.removed_identities
                    .iter()
                    .cloned()
                    .map(CoreValue::Str)
                    .collect(),
            ),
        ),
        (
            "added_extensions".into(),
            CoreValue::Array(
                d.added_extensions
                    .iter()
                    .cloned()
                    .map(CoreValue::Str)
                    .collect(),
            ),
        ),
    ])
}

fn audit_record_preimage_entries(r: &AuditRecord) -> Vec<(String, CoreValue)> {
    let mut entries = vec![
        ("seq".into(), CoreValue::Int(BigInt::from(r.seq))),
        ("action".into(), CoreValue::Str(r.action.clone())),
        ("tool".into(), CoreValue::Str(r.tool.clone())),
    ];
    if let Some(tid) = &r.target_id {
        entries.push(("target_id".into(), CoreValue::Str(tid.clone())));
    }
    entries.push(("status".into(), CoreValue::Str(r.status.clone())));
    if let Some(ac) = r.auth_code {
        entries.push(("auth_code".into(), CoreValue::Str(ac.as_str().into())));
    }
    if let Some(prev_sha) = &r.prev_artifact_sha256 {
        entries.push((
            "prev_artifact_sha256".into(),
            CoreValue::Str(prev_sha.clone()),
        ));
    }
    if let Some(art_sha) = &r.artifact_sha256 {
        entries.push(("artifact_sha256".into(), CoreValue::Str(art_sha.clone())));
    }
    entries.push(("args_sha256".into(), CoreValue::Str(r.args_sha256.clone())));
    entries.push(("result_ok".into(), CoreValue::Bool(r.result_ok)));
    if let Some(delta) = &r.rule_delta {
        entries.push(("rule_delta".into(), rule_delta_to_core_value(delta)));
    }
    entries.push((
        "prev_entry_hash".into(),
        CoreValue::Str(r.prev_entry_hash.clone()),
    ));
    entries
}

fn audit_record_to_core_value(r: &AuditRecord) -> CoreValue {
    let mut entries = audit_record_preimage_entries(r);
    entries.push(("entry_hash".into(), CoreValue::Str(r.entry_hash.clone())));
    CoreValue::Object(entries)
}

/// Verify an ordered hash-chained [`AuditRecord`] sequence from `seq = 0`.
pub fn verify_audit_chain(records: &[AuditRecord]) -> bool {
    let mut prev_hash = zero_hash();
    for (i, rec) in records.iter().enumerate() {
        if rec.seq != i || rec.prev_entry_hash != prev_hash {
            return false;
        }
        let Ok(preimage) =
            core_value_to_json(&CoreValue::Object(audit_record_preimage_entries(rec)))
        else {
            return false;
        };
        let expected = sha256_hex(&[&preimage]);
        if rec.entry_hash != expected {
            return false;
        }
        prev_hash = rec.entry_hash.clone();
    }
    true
}

// ---------------- registry entry types & helpers ----------------

#[derive(Clone)]
struct RegisteredModelEntry {
    id: String,
    kind: RegisteredModelKind,
    envelope: IrEnvelope,
    model: CompiledModel,
    schema: Option<CompiledSchema>,
    contract_sha256: String,
    pinned: bool,
    portable: bool,
    source: Option<String>,
    summary: ModelSummary,
    member_kinds: HashMap<String, HashMap<String, &'static str>>,
    sole_input_name: Option<String>,
}

#[derive(Clone)]
struct RegisteredTransitionEntry {
    id: String,
    envelope: TransitionIrEnvelope,
    compiled: CompiledTransition,
    contract_sha256: String,
    pinned: bool,
    portable: bool,
    source: Option<String>,
    inspection: TransitionInspection,
}

fn resolve_policy(p: Option<&AuthorityPolicy>) -> ResolvedAuthorityPolicy {
    let mut allowed_extensions = p
        .and_then(|x| x.extension_policy.as_ref())
        .map(|e| e.allowed_extensions.clone())
        .unwrap_or_default();
    allowed_extensions.sort();

    let mut allowed_roots = p
        .and_then(|x| x.secret_policy.as_ref())
        .map(|s| s.allowed_roots.clone())
        .unwrap_or_default();
    allowed_roots.sort();

    let mut redact_paths = p
        .and_then(|x| x.secret_policy.as_ref())
        .map(|s| s.redact_paths.clone())
        .unwrap_or_default();
    redact_paths.sort();

    ResolvedAuthorityPolicy {
        rule_policy: p.and_then(|x| x.rule_policy).unwrap_or(RulePolicy::Locked),
        forbid_rule_weakening: p.and_then(|x| x.forbid_rule_weakening).unwrap_or(true),
        advertise_locked_policy_tools: p
            .and_then(|x| x.advertise_locked_policy_tools)
            .unwrap_or(false),
        data_policy: p
            .and_then(|x| x.data_policy)
            .unwrap_or(DataPolicy::ValidateAndEvaluate),
        extension_policy: ExtensionPolicy {
            allow_non_portable: p
                .and_then(|x| x.extension_policy.as_ref())
                .map(|e| e.allow_non_portable)
                .unwrap_or(false),
            allowed_extensions,
        },
        secret_policy: SecretPolicy {
            allow_dynamic_files: p
                .and_then(|x| x.secret_policy.as_ref())
                .map(|s| s.allow_dynamic_files)
                .unwrap_or(false),
            allowed_roots,
            redact_paths,
        },
    }
}

fn collect_member_kind_index(
    summary: &ModelSummary,
) -> HashMap<String, HashMap<String, &'static str>> {
    let mut out: HashMap<String, HashMap<String, &'static str>> = HashMap::new();
    for m in &summary.modules {
        for t in &m.types {
            let map = out.entry(t.name.clone()).or_default();
            for mem in &t.members {
                let kind_str = match mem.kind.as_str() {
                    "required" => Some("required"),
                    "optional" => Some("optional"),
                    "defaulted" => Some("defaulted"),
                    "derived" => Some("derived"),
                    "hidden" => Some("hidden"),
                    _ => None,
                };
                if let Some(ks) = kind_str {
                    map.insert(mem.name.clone(), ks);
                }
            }
        }
    }
    out
}

fn find_sole_input_name(summary: &ModelSummary) -> Option<String> {
    let mut names = Vec::new();
    for m in &summary.modules {
        for inp in &m.inputs {
            names.push(inp.name.clone());
        }
    }
    if names.len() == 1 {
        names.into_iter().next()
    } else {
        None
    }
}

fn collect_model_extensions(env: &IrEnvelope) -> Vec<String> {
    dedupe_sorted(&env.extensions)
}

fn collect_transition_extensions(env: &TransitionIrEnvelope) -> Vec<String> {
    let mut all = env.extensions.clone();
    all.extend(env.state_model.extensions.clone());
    if let Some(em) = &env.event_model {
        all.extend(em.extensions.clone());
    }
    dedupe_sorted(&all)
}

fn check_extension_policy(extensions: &[String], policy: &ExtensionPolicy) -> Result<(), String> {
    if extensions.is_empty() {
        return Ok(());
    }
    if !policy.allow_non_portable {
        return Err(format!(
            "non-portable extension(s) rejected by extension_policy: {}",
            extensions.join(", ")
        ));
    }
    let allowed: HashSet<&str> = policy
        .allowed_extensions
        .iter()
        .map(String::as_str)
        .collect();
    let denied: Vec<&str> = extensions
        .iter()
        .map(String::as_str)
        .filter(|e| !allowed.contains(*e))
        .collect();
    if !denied.is_empty() {
        return Err(format!(
            "extension(s) not in allowed_extensions: {}",
            denied.join(", ")
        ));
    }
    Ok(())
}

fn is_path_bearing_arg_key(k: &str) -> bool {
    matches!(
        k,
        "file" | "path" | "source_path" | "model_path" | "transition_path" | "uri"
    )
}

fn scan_env_directives(val: &CoreValue) -> Option<String> {
    match val {
        CoreValue::Str(s) => {
            let lower = s.trim().to_ascii_lowercase();
            if lower.starts_with("$env:") || lower.starts_with("env://") {
                Some(format!(
                    "environment/secret directive in tool argument is forbidden: {s}"
                ))
            } else {
                None
            }
        }
        CoreValue::Array(items) => items.iter().find_map(scan_env_directives),
        CoreValue::Object(entries) => entries.iter().find_map(|(_, v)| scan_env_directives(v)),
        _ => None,
    }
}

fn check_secret_policy(args_core: &CoreValue, policy: &SecretPolicy) -> Result<(), String> {
    if let Some(hit) = scan_env_directives(args_core) {
        return Err(hit);
    }
    if let CoreValue::Object(entries) = args_core {
        for (k, v) in entries {
            if !is_path_bearing_arg_key(k) {
                continue;
            }
            let CoreValue::Str(s) = v else { continue };
            if s.is_empty() {
                continue;
            }
            if !policy.allow_dynamic_files {
                return Err(format!(
                    "dynamic host path argument \"{k}\" denied by secret_policy"
                ));
            }
            if s.contains("..") {
                return Err(format!("path traversal in \"{k}\" denied by secret_policy"));
            }
            let in_root = !policy.allowed_roots.is_empty()
                && policy.allowed_roots.iter().any(|root| {
                    s == root
                        || (root.ends_with('/') && s.starts_with(root.as_str()))
                        || (!root.ends_with('/') && s.starts_with(&format!("{root}/")))
                });
            if !in_root {
                return Err(format!(
                    "host path in \"{k}\" is outside secret_policy.allowed_roots"
                ));
            }
            if policy
                .redact_paths
                .iter()
                .any(|rp| s == rp || s.starts_with(&format!("{rp}/")))
            {
                return Err(format!(
                    "host path in \"{k}\" matches secret_policy.redact_paths"
                ));
            }
        }
    }
    Ok(())
}

fn split_redact_segs(s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = if s.starts_with("$.") {
        out.push("$".to_string());
        2
    } else if s == "$" {
        return Some(vec!["$".to_string()]);
    } else if s.starts_with("$[") {
        out.push("$".to_string());
        1
    } else {
        0
    };
    while i < bytes.len() {
        if bytes[i] == b'.' {
            i += 1;
            continue;
        }
        if bytes[i] == b'[' {
            let rel_end = s[i..].find(']')?;
            let j = i + rel_end;
            let mut inner = s[i + 1..j].to_string();
            if inner.starts_with('"') && inner.ends_with('"') {
                if let Ok(CoreValue::Str(parsed)) = json_to_core_value(&inner) {
                    inner = parsed;
                } else {
                    return None;
                }
            }
            out.push(inner);
            i = j + 1;
            continue;
        }
        let next_dot = s[i..].find('.').map(|p| i + p);
        let next_brk = s[i..].find('[').map(|p| i + p);
        let end = match (next_dot, next_brk) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => s.len(),
        };
        if end == i {
            return None;
        }
        out.push(s[i..end].to_string());
        i = end;
    }
    Some(out)
}

fn redact_pattern_matches(pattern: &str, path: &str) -> bool {
    if pattern == path
        || path.starts_with(&format!("{pattern}."))
        || path.starts_with(&format!("{pattern}["))
    {
        return true;
    }
    if !pattern.contains('*') {
        return false;
    }
    let (Some(p_segs), Some(c_segs)) = (split_redact_segs(pattern), split_redact_segs(path)) else {
        return false;
    };
    if p_segs.len() > c_segs.len() {
        return false;
    }
    p_segs
        .iter()
        .zip(c_segs.iter())
        .all(|(p, c)| p == "*" || p == c)
}

fn redact_core_value(
    val: &CoreValue,
    segs: &mut Vec<Seg>,
    redact_patterns: &[String],
    out_paths: &mut BTreeSet<String>,
) -> CoreValue {
    if redact_patterns.is_empty() {
        return val.clone();
    }
    let p = path_str(segs, None);
    if redact_patterns
        .iter()
        .any(|pat| redact_pattern_matches(pat, &p))
    {
        out_paths.insert(p);
        return CoreValue::Str("[REDACTED]".to_string());
    }
    match val {
        CoreValue::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                segs.push(Seg::Idx(idx));
                out.push(redact_core_value(item, segs, redact_patterns, out_paths));
                segs.pop();
            }
            CoreValue::Array(out)
        }
        CoreValue::Object(entries) => {
            let mut out = Vec::with_capacity(entries.len());
            for (k, v) in entries {
                segs.push(Seg::Name(Rc::from(k.as_str())));
                out.push((
                    k.clone(),
                    redact_core_value(v, segs, redact_patterns, out_paths),
                ));
                segs.pop();
            }
            CoreValue::Object(out)
        }
        other => other.clone(),
    }
}

// ---------------- canonical CoreValue encoders for tool outputs ----------------

fn core_diag_to_agent_diag(d: &CoreDiagnostic) -> AgentDiagnostic {
    AgentDiagnostic {
        file: d.file.clone(),
        code: d.code.clone(),
        id: d.id.clone(),
        severity: d.severity,
        message: d.message.clone(),
        path: d.path.clone(),
        location: d.location.clone(),
        rule_node_id: None,
    }
}

fn agent_diag_to_core_value(d: &AgentDiagnostic) -> CoreValue {
    let mut entries = vec![("file".into(), CoreValue::Str(d.file.clone()))];
    if let Some(code) = &d.code {
        entries.push(("code".into(), CoreValue::Str(code.clone())));
    }
    if let Some(id) = &d.id {
        entries.push(("id".into(), CoreValue::Str(id.clone())));
    }
    entries.push((
        "severity".into(),
        CoreValue::Str(d.severity.as_str().into()),
    ));
    entries.push(("message".into(), CoreValue::Str(d.message.clone())));
    entries.push(("path".into(), CoreValue::Str(d.path.clone())));
    if let Some(loc) = &d.location {
        entries.push((
            "location".into(),
            CoreValue::Object(vec![
                ("file".into(), CoreValue::Str(loc.file.clone())),
                ("line".into(), CoreValue::Int(BigInt::from(loc.line))),
                ("col".into(), CoreValue::Int(BigInt::from(loc.col))),
            ]),
        ));
    }
    if let Some(rnid) = &d.rule_node_id {
        entries.push(("rule_node_id".into(), CoreValue::Str(rnid.clone())));
    }
    CoreValue::Object(entries)
}

fn transition_issue_to_core_value(i: &TransitionIssue) -> CoreValue {
    let mut entries = vec![("phase".into(), CoreValue::Str(i.phase.as_str().into()))];
    if let Some(code) = &i.code {
        entries.push(("code".into(), CoreValue::Str(code.clone())));
    }
    if let Some(id) = &i.id {
        entries.push(("id".into(), CoreValue::Str(id.clone())));
    }
    entries.push((
        "severity".into(),
        CoreValue::Str(i.severity.as_str().into()),
    ));
    entries.push(("message".into(), CoreValue::Str(i.message.clone())));
    entries.push(("path".into(), CoreValue::Str(i.path.clone())));
    entries.push(("decl_path".into(), CoreValue::Str(i.decl_path.clone())));
    if let Some(bp) = &i.before_path {
        entries.push(("before_path".into(), CoreValue::Str(bp.clone())));
    }
    if let Some(ap) = &i.after_path {
        entries.push(("after_path".into(), CoreValue::Str(ap.clone())));
    }
    if let Some(ep) = &i.event_path {
        entries.push(("event_path".into(), CoreValue::Str(ep.clone())));
    }
    if let Some(ent) = &i.entity {
        entries.push((
            "entity".into(),
            CoreValue::Object(vec![
                ("type".into(), CoreValue::Str(ent.entity_type.clone())),
                ("key".into(), CoreValue::Str(ent.key.clone())),
            ]),
        ));
    }
    CoreValue::Object(entries)
}

fn entity_diff_item_to_cv(it: &crate::transition::EntityDiffItem) -> CoreValue {
    CoreValue::Object(vec![
        ("type".into(), CoreValue::Str(it.entity_type.clone())),
        ("key".into(), CoreValue::Str(it.key.clone())),
        ("status".into(), CoreValue::Str(it.status.as_str().into())),
        ("moved".into(), CoreValue::Bool(it.moved)),
        ("modified".into(), CoreValue::Bool(it.modified)),
        (
            "before_path".into(),
            match &it.before_path {
                Some(s) => CoreValue::Str(s.clone()),
                None => CoreValue::Null,
            },
        ),
        (
            "after_path".into(),
            match &it.after_path {
                Some(s) => CoreValue::Str(s.clone()),
                None => CoreValue::Null,
            },
        ),
        (
            "modified_fields".into(),
            CoreValue::Array(
                it.modified_fields
                    .iter()
                    .cloned()
                    .map(CoreValue::Str)
                    .collect(),
            ),
        ),
    ])
}

fn state_diff_to_core_value(diff: &StateDiff) -> CoreValue {
    let mut type_names: Vec<&String> = diff.by_type.keys().collect();
    type_names.sort();
    let by_type_entries: Vec<(String, CoreValue)> = type_names
        .into_iter()
        .map(|t_name| {
            let grp = &diff.by_type[t_name];
            (
                t_name.clone(),
                CoreValue::Object(vec![
                    (
                        "added".into(),
                        CoreValue::Array(grp.added.iter().map(entity_diff_item_to_cv).collect()),
                    ),
                    (
                        "removed".into(),
                        CoreValue::Array(grp.removed.iter().map(entity_diff_item_to_cv).collect()),
                    ),
                    (
                        "moved".into(),
                        CoreValue::Array(grp.moved.iter().map(entity_diff_item_to_cv).collect()),
                    ),
                    (
                        "modified".into(),
                        CoreValue::Array(grp.modified.iter().map(entity_diff_item_to_cv).collect()),
                    ),
                    (
                        "unchanged".into(),
                        CoreValue::Array(
                            grp.unchanged.iter().map(entity_diff_item_to_cv).collect(),
                        ),
                    ),
                ]),
            )
        })
        .collect();
    CoreValue::Object(vec![
        ("ok".into(), CoreValue::Bool(diff.ok)),
        ("stuttering".into(), CoreValue::Bool(diff.stuttering)),
        ("has_changes".into(), CoreValue::Bool(diff.has_changes)),
        (
            "before_hash".into(),
            CoreValue::Str(diff.before_hash.clone()),
        ),
        ("after_hash".into(), CoreValue::Str(diff.after_hash.clone())),
        ("by_type".into(), CoreValue::Object(by_type_entries)),
        (
            "changes".into(),
            CoreValue::Array(diff.changes.iter().map(entity_diff_item_to_cv).collect()),
        ),
        (
            "issues".into(),
            CoreValue::Array(
                diff.issues
                    .iter()
                    .map(transition_issue_to_core_value)
                    .collect(),
            ),
        ),
    ])
}

fn model_summary_to_core_value(s: &ModelSummary) -> CoreValue {
    CoreValue::Object(vec![
        ("ir_version".into(), CoreValue::Str(s.ir_version.clone())),
        ("entry".into(), CoreValue::Str(s.entry.clone())),
        ("portable".into(), CoreValue::Bool(s.portable)),
        (
            "modules".into(),
            CoreValue::Array(
                s.modules
                    .iter()
                    .map(|m| {
                        CoreValue::Object(vec![
                            ("id".into(), CoreValue::Str(m.id.clone())),
                            (
                                "types".into(),
                                CoreValue::Array(
                                    m.types
                                        .iter()
                                        .map(|t| {
                                            CoreValue::Object(vec![
                                                ("name".into(), CoreValue::Str(t.name.clone())),
                                                ("exported".into(), CoreValue::Bool(t.exported)),
                                                (
                                                    "params".into(),
                                                    CoreValue::Array(
                                                        t.params
                                                            .iter()
                                                            .cloned()
                                                            .map(CoreValue::Str)
                                                            .collect(),
                                                    ),
                                                ),
                                                ("kind".into(), CoreValue::Str(t.kind.clone())),
                                                ("open".into(), CoreValue::Bool(t.open)),
                                                (
                                                    "members".into(),
                                                    CoreValue::Array(
                                                        t.members
                                                            .iter()
                                                            .map(|mem| {
                                                                CoreValue::Object(vec![
                                                                    (
                                                                        "name".into(),
                                                                        CoreValue::Str(
                                                                            mem.name.clone(),
                                                                        ),
                                                                    ),
                                                                    (
                                                                        "kind".into(),
                                                                        CoreValue::Str(
                                                                            mem.kind.clone(),
                                                                        ),
                                                                    ),
                                                                    (
                                                                        "has_type".into(),
                                                                        CoreValue::Bool(
                                                                            mem.has_type,
                                                                        ),
                                                                    ),
                                                                ])
                                                            })
                                                            .collect(),
                                                    ),
                                                ),
                                                (
                                                    "refs".into(),
                                                    CoreValue::Array(
                                                        t.refs
                                                            .iter()
                                                            .map(|r| {
                                                                CoreValue::Object(vec![
                                                                    (
                                                                        "member".into(),
                                                                        CoreValue::Str(
                                                                            r.member.clone(),
                                                                        ),
                                                                    ),
                                                                    (
                                                                        "target".into(),
                                                                        CoreValue::Str(
                                                                            r.target.clone(),
                                                                        ),
                                                                    ),
                                                                ])
                                                            })
                                                            .collect(),
                                                    ),
                                                ),
                                                (
                                                    "referrers".into(),
                                                    CoreValue::Array(
                                                        t.referrers
                                                            .iter()
                                                            .map(|r| {
                                                                CoreValue::Object(vec![
                                                                    (
                                                                        "in_member".into(),
                                                                        CoreValue::Str(
                                                                            r.in_member.clone(),
                                                                        ),
                                                                    ),
                                                                    (
                                                                        "source_type".into(),
                                                                        CoreValue::Str(
                                                                            r.source_type.clone(),
                                                                        ),
                                                                    ),
                                                                    (
                                                                        "source_member".into(),
                                                                        CoreValue::Str(
                                                                            r.source_member.clone(),
                                                                        ),
                                                                    ),
                                                                ])
                                                            })
                                                            .collect(),
                                                    ),
                                                ),
                                                (
                                                    "constraints".into(),
                                                    CoreValue::Array(
                                                        t.constraints
                                                            .iter()
                                                            .map(|c| {
                                                                CoreValue::Object(vec![
                                                                    (
                                                                        "name".into(),
                                                                        CoreValue::Str(
                                                                            c.name.clone(),
                                                                        ),
                                                                    ),
                                                                    (
                                                                        "severity".into(),
                                                                        CoreValue::Str(
                                                                            c.severity.clone(),
                                                                        ),
                                                                    ),
                                                                ])
                                                            })
                                                            .collect(),
                                                    ),
                                                ),
                                            ])
                                        })
                                        .collect(),
                                ),
                            ),
                            (
                                "inputs".into(),
                                CoreValue::Array(
                                    m.inputs
                                        .iter()
                                        .map(|i| {
                                            CoreValue::Object(vec![
                                                ("name".into(), CoreValue::Str(i.name.clone())),
                                                ("exported".into(), CoreValue::Bool(i.exported)),
                                                (
                                                    "has_fallback".into(),
                                                    CoreValue::Bool(i.has_fallback),
                                                ),
                                            ])
                                        })
                                        .collect(),
                                ),
                            ),
                            (
                                "outputs".into(),
                                CoreValue::Array(
                                    m.outputs
                                        .iter()
                                        .map(|o| {
                                            CoreValue::Object(vec![
                                                ("name".into(), CoreValue::Str(o.name.clone())),
                                                ("exported".into(), CoreValue::Bool(o.exported)),
                                            ])
                                        })
                                        .collect(),
                                ),
                            ),
                            (
                                "diagnostics".into(),
                                CoreValue::Array(
                                    m.diagnostics
                                        .iter()
                                        .map(|d| {
                                            CoreValue::Object(vec![
                                                ("name".into(), CoreValue::Str(d.name.clone())),
                                                (
                                                    "severity".into(),
                                                    CoreValue::Str(d.severity.clone()),
                                                ),
                                                ("exported".into(), CoreValue::Bool(d.exported)),
                                            ])
                                        })
                                        .collect(),
                                ),
                            ),
                        ])
                    })
                    .collect(),
            ),
        ),
    ])
}

fn ref_edge_to_core_value(r: &RuntimeRefEdge) -> CoreValue {
    let mut entries = vec![
        ("from".into(), CoreValue::Str(r.from.clone())),
        ("member".into(), CoreValue::Str(r.member.clone())),
        ("slotPath".into(), CoreValue::Str(r.slot_path.clone())),
        ("to".into(), CoreValue::Str(r.to.clone())),
    ];
    if let Some(tt) = &r.target_type {
        entries.push(("targetType".into(), CoreValue::Str(tt.clone())));
    }
    CoreValue::Object(entries)
}

// ---------------- canonical tool catalog & name normalization ----------------

/// Normalize canonical underscore tool names and Strategy §8.1 dotted aliases (`"model.validate"` -> `"model_validate"`).
pub fn normalize_tool_name(raw_name: &str) -> Option<&'static str> {
    match raw_name {
        "registry_list" | "registry.list" => Some("registry_list"),
        "model_describe" | "model.describe" => Some("model_describe"),
        "model_validate" | "model.validate" => Some("model_validate"),
        "model_evaluate" | "model.evaluate" => Some("model_evaluate"),
        "model_explain" | "model.explain" => Some("model_explain"),
        "model_impact" | "model.impact" => Some("model_impact"),
        "transition_describe" | "transition.describe" => Some("transition_describe"),
        "transition_check" | "transition.check" => Some("transition_check"),
        "transition_apply" | "transition.apply" => Some("transition_apply"),
        "policy_register_model" | "policy.register_model" => Some("policy_register_model"),
        "policy_register_transition" | "policy.register_transition" => {
            Some("policy_register_transition")
        }
        "audit_log" | "audit.log" => Some("audit_log"),
        _ => None,
    }
}

struct ToolSpecMeta {
    name: &'static str,
    description: &'static str,
    read_only_hint: bool,
    destructive_hint: bool,
    idempotent_hint: bool,
    open_world_hint: bool,
    input_schema_json: &'static str,
}

const TOOL_SPECS: &[ToolSpecMeta] = &[
    ToolSpecMeta {
        name: "registry_list",
        description: "List all registered models, schemas, and state transitions with their SHA-256 contract digests, pin flags, and portability flags.",
        read_only_hint: true,
        destructive_hint: false,
        idempotent_hint: true,
        open_world_hint: false,
        input_schema_json: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
    },
    ToolSpecMeta {
        name: "model_describe",
        description: "Inspect a registered model or schema summary, dependency counts, and optional Draft 2020-12 JSON Schema with semantic loss report.",
        read_only_hint: true,
        destructive_hint: false,
        idempotent_hint: true,
        open_world_hint: false,
        input_schema_json: r#"{"type":"object","required":["model_id"],"properties":{"model_id":{"type":"string","description":"Registered model or schema identifier."},"include_json_schema":{"type":"boolean","description":"Include generated Draft 2020-12 JSON Schema and loss report."},"include_dependencies":{"type":"boolean","description":"Include static dependency overview (defaults to true)."},"loss_policy":{"type":"string","enum":["annotate","reject","strip","report","strict","embed"],"description":"Loss handling policy when exporting JSON Schema."}},"additionalProperties":false}"#,
    },
    ToolSpecMeta {
        name: "model_validate",
        description: "Validate input documents or value payloads against a registered model/schema using exact Decl type, constraint, ref<T>, and $referrers checks.",
        read_only_hint: true,
        destructive_hint: false,
        idempotent_hint: true,
        open_world_hint: false,
        input_schema_json: r#"{"type":"object","required":["model_id"],"properties":{"model_id":{"type":"string"},"inputs":{"type":"object","additionalProperties":true},"input_json":{"type":"object","additionalProperties":{"type":"string"}},"value":{},"value_json":{"type":"string"},"fail_on_warn":{"type":"boolean"}},"additionalProperties":false}"#,
    },
    ToolSpecMeta {
        name: "model_evaluate",
        description: "Evaluate a registered model/schema with defaults and derived members, returning canonical lossless outputs_json and decoded outputs.",
        read_only_hint: true,
        destructive_hint: false,
        idempotent_hint: true,
        open_world_hint: false,
        input_schema_json: r#"{"type":"object","required":["model_id"],"properties":{"model_id":{"type":"string"},"inputs":{"type":"object","additionalProperties":true},"input_json":{"type":"object","additionalProperties":{"type":"string"}},"value":{},"value_json":{"type":"string"},"outputs":{"type":"array","items":{"type":"string"}}},"additionalProperties":false}"#,
    },
    ToolSpecMeta {
        name: "model_explain",
        description: "Explain validation or constraint failures by tracing dependency reads, ref<T>/$referrers edges, and editable_inputs (excluding derived/hidden fields).",
        read_only_hint: true,
        destructive_hint: false,
        idempotent_hint: true,
        open_world_hint: false,
        input_schema_json: r#"{"type":"object","required":["model_id"],"properties":{"model_id":{"type":"string"},"inputs":{"type":"object","additionalProperties":true},"input_json":{"type":"object","additionalProperties":{"type":"string"}},"value":{},"value_json":{"type":"string"},"target_path":{"type":"string"},"diagnostic_id":{"type":"string"},"max_depth":{"type":"integer","minimum":1}},"additionalProperties":false}"#,
    },
    ToolSpecMeta {
        name: "model_impact",
        description: "Compute static symbol blast radius or runtime slot blast radius including affected constraints and inbound ref<T>/$referrers edges.",
        read_only_hint: true,
        destructive_hint: false,
        idempotent_hint: true,
        open_world_hint: false,
        input_schema_json: r#"{"type":"object","required":["model_id"],"properties":{"model_id":{"type":"string"},"changed_paths":{"type":"array","items":{"type":"string"}},"symbol_ids":{"type":"array","items":{"type":"string"}},"inputs":{"type":"object","additionalProperties":true},"input_json":{"type":"object","additionalProperties":{"type":"string"}},"value":{},"value_json":{"type":"string"},"transitive":{"type":"boolean"}},"additionalProperties":false}"#,
    },
    ToolSpecMeta {
        name: "transition_describe",
        description: "Inspect a registered CompiledTransition state-transition contract including identities, transitions, frame policies, and invariants.",
        read_only_hint: true,
        destructive_hint: false,
        idempotent_hint: true,
        open_world_hint: false,
        input_schema_json: r#"{"type":"object","required":["transition_id"],"properties":{"transition_id":{"type":"string"}},"additionalProperties":false}"#,
    },
    ToolSpecMeta {
        name: "transition_check",
        description: "Verify a single transition step, pure state-pair invariants, bounded trace, or 3-way semantic merge against a registered transition contract.",
        read_only_hint: true,
        destructive_hint: false,
        idempotent_hint: true,
        open_world_hint: false,
        input_schema_json: r#"{"type":"object","required":["transition_id"],"properties":{"transition_id":{"type":"string"},"operation":{"type":"string","enum":["check","invariants","trace","merge"]},"transition":{"type":"string"},"incremental":{"type":"boolean"},"enforce_deterministic_match":{"type":"boolean"},"before":{},"before_json":{"type":"string"},"event":{},"event_json":{"type":"string"},"after":{},"after_json":{"type":"string"},"states":{"type":"array"},"states_json":{"type":"array","items":{"type":"string"}},"steps":{"type":"array"},"base":{},"base_json":{"type":"string"},"left":{},"left_json":{"type":"string"},"right":{},"right_json":{"type":"string"},"policy":{"type":"string"}},"additionalProperties":false}"#,
    },
    ToolSpecMeta {
        name: "transition_apply",
        description: "Purely execute a functional transition or simulate a multi-step trace, returning canonical after_state_json, hashes, diff, and diagnostics.",
        read_only_hint: true,
        destructive_hint: false,
        idempotent_hint: true,
        open_world_hint: false,
        input_schema_json: r#"{"type":"object","required":["transition_id"],"properties":{"transition_id":{"type":"string"},"operation":{"type":"string","enum":["apply","simulate_trace"]},"transition":{"type":"string"},"incremental":{"type":"boolean"},"before":{},"before_json":{"type":"string"},"event":{},"event_json":{"type":"string"},"steps":{"type":"array"},"stop_on_error":{"type":"boolean"},"max_steps":{"type":"integer","minimum":0}},"additionalProperties":false}"#,
    },
    ToolSpecMeta {
        name: "policy_register_model",
        description: "Register or replace a decl-ir/v1 model envelope subject to AuthorityPolicy, SHA-256 pinning, and anti-rule-weakening checks.",
        read_only_hint: false,
        destructive_hint: true,
        idempotent_hint: false,
        open_world_hint: false,
        input_schema_json: r#"{"type":"object","required":["model_id","model_ir_json"],"properties":{"model_id":{"type":"string"},"model_ir_json":{"type":"string"},"pinned":{"type":"boolean"},"expected_sha256":{"type":"string"}},"additionalProperties":false}"#,
    },
    ToolSpecMeta {
        name: "policy_register_transition",
        description: "Register or replace a decl-transition/v1 contract subject to AuthorityPolicy, SHA-256 pinning, and anti-rule-weakening checks.",
        read_only_hint: false,
        destructive_hint: true,
        idempotent_hint: false,
        open_world_hint: false,
        input_schema_json: r#"{"type":"object","required":["transition_id","transition_ir_json"],"properties":{"transition_id":{"type":"string"},"transition_ir_json":{"type":"string"},"pinned":{"type":"boolean"},"expected_sha256":{"type":"string"}},"additionalProperties":false}"#,
    },
    ToolSpecMeta {
        name: "audit_log",
        description: "Return the deterministic SHA-256 hash-chained audit trail with chain_valid verification and allowed/denied/error counters.",
        read_only_hint: true,
        destructive_hint: false,
        idempotent_hint: true,
        open_world_hint: false,
        input_schema_json: r#"{"type":"object","properties":{"since_seq":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1}},"additionalProperties":false}"#,
    },
];

fn build_static_overview(graph: &StaticDependencyGraph) -> CoreValue {
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    let mut constraints = Vec::new();
    for n in &graph.nodes {
        match n.kind {
            StaticDependencyNodeKind::Input => inputs.push(n.id.clone()),
            StaticDependencyNodeKind::Output => outputs.push(n.id.clone()),
            StaticDependencyNodeKind::Assert => constraints.push(n.id.clone()),
            _ => {}
        }
    }
    CoreValue::Object(vec![
        (
            "node_count".into(),
            CoreValue::Int(BigInt::from(graph.nodes.len())),
        ),
        (
            "edge_count".into(),
            CoreValue::Int(BigInt::from(graph.edges.len())),
        ),
        (
            "inputs".into(),
            CoreValue::Array(
                dedupe_sorted(&inputs)
                    .into_iter()
                    .map(CoreValue::Str)
                    .collect(),
            ),
        ),
        (
            "outputs".into(),
            CoreValue::Array(
                dedupe_sorted(&outputs)
                    .into_iter()
                    .map(CoreValue::Str)
                    .collect(),
            ),
        ),
        (
            "constraints".into(),
            CoreValue::Array(
                dedupe_sorted(&constraints)
                    .into_iter()
                    .map(CoreValue::Str)
                    .collect(),
            ),
        ),
    ])
}

fn transition_inspection_to_core_value(
    env: &TransitionIrEnvelope,
    insp: &TransitionInspection,
) -> CoreValue {
    let frame_by_tr: HashMap<&str, Option<&TransitionFrame>> = env
        .transitions
        .iter()
        .map(|t| (t.name.as_str(), t.frame.as_ref()))
        .collect();
    let transitions_entries: Vec<(String, CoreValue)> = insp
        .transition_names
        .iter()
        .map(|name| {
            let tr = &insp.transitions[name];
            let frame = frame_by_tr.get(name.as_str()).copied().flatten();
            let mut items = vec![
                ("kind".into(), CoreValue::Str(tr.kind.as_str().into())),
                ("has_compute".into(), CoreValue::Bool(tr.has_compute)),
                (
                    "preconditions".into(),
                    CoreValue::Array(
                        tr.preconditions
                            .iter()
                            .cloned()
                            .map(CoreValue::Str)
                            .collect(),
                    ),
                ),
                (
                    "postconditions".into(),
                    CoreValue::Array(
                        tr.postconditions
                            .iter()
                            .cloned()
                            .map(CoreValue::Str)
                            .collect(),
                    ),
                ),
                ("has_frame".into(), CoreValue::Bool(tr.has_frame)),
            ];
            if let Some(fr) = frame {
                let mut f_entries = vec![(
                    "default".into(),
                    CoreValue::Str(fr.default_policy.as_str().into()),
                )];
                if let Some(muts) = &fr.mutable_entities {
                    f_entries.push((
                        "mutable_entities".into(),
                        CoreValue::Array(
                            muts.iter()
                                .map(|m| {
                                    let mut me = vec![(
                                        "type".into(),
                                        CoreValue::Str(m.entity_type.clone()),
                                    )];
                                    if let Some(fields) = &m.fields {
                                        me.push((
                                            "fields".into(),
                                            CoreValue::Array(
                                                fields
                                                    .iter()
                                                    .cloned()
                                                    .map(CoreValue::Str)
                                                    .collect(),
                                            ),
                                        ));
                                    }
                                    CoreValue::Object(me)
                                })
                                .collect(),
                        ),
                    ));
                }
                if let Some(aa) = &fr.allow_add {
                    f_entries.push((
                        "allow_add".into(),
                        CoreValue::Array(aa.iter().cloned().map(CoreValue::Str).collect()),
                    ));
                }
                if let Some(fa) = &fr.forbid_add {
                    f_entries.push((
                        "forbid_add".into(),
                        CoreValue::Array(fa.iter().cloned().map(CoreValue::Str).collect()),
                    ));
                }
                if let Some(ar) = &fr.allow_remove {
                    f_entries.push((
                        "allow_remove".into(),
                        CoreValue::Array(ar.iter().cloned().map(CoreValue::Str).collect()),
                    ));
                }
                if let Some(fr_rem) = &fr.forbid_remove {
                    f_entries.push((
                        "forbid_remove".into(),
                        CoreValue::Array(fr_rem.iter().cloned().map(CoreValue::Str).collect()),
                    ));
                }
                items.push(("frame".into(), CoreValue::Object(f_entries)));
            }
            (name.clone(), CoreValue::Object(items))
        })
        .collect();

    CoreValue::Object(vec![
        (
            "transition_ir_version".into(),
            CoreValue::Str(insp.transition_ir_version.clone()),
        ),
        ("name".into(), CoreValue::Str(insp.name.clone())),
        ("state_type".into(), CoreValue::Str(insp.state_type.clone())),
        (
            "identities".into(),
            CoreValue::Array(
                insp.identities
                    .iter()
                    .map(|id| {
                        let mut ies = vec![
                            ("type".into(), CoreValue::Str(id.entity_type.clone())),
                            (
                                "key".into(),
                                CoreValue::Array(
                                    id.key.iter().cloned().map(CoreValue::Str).collect(),
                                ),
                            ),
                            ("scope".into(), CoreValue::Str(id.scope.as_str().into())),
                        ];
                        if let Some(sep) = &id.separator {
                            ies.push(("separator".into(), CoreValue::Str(sep.clone())));
                        }
                        CoreValue::Object(ies)
                    })
                    .collect(),
            ),
        ),
        (
            "transition_names".into(),
            CoreValue::Array(
                insp.transition_names
                    .iter()
                    .cloned()
                    .map(CoreValue::Str)
                    .collect(),
            ),
        ),
        ("transitions".into(), CoreValue::Object(transitions_entries)),
        (
            "entity_invariants".into(),
            CoreValue::Array(
                insp.entity_invariants
                    .iter()
                    .map(|ei| {
                        CoreValue::Object(vec![
                            ("kind".into(), CoreValue::Str(ei.kind.clone())),
                            ("name".into(), CoreValue::Str(ei.name.clone())),
                            ("type".into(), CoreValue::Str(ei.entity_type.clone())),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "state_invariants".into(),
            CoreValue::Array(
                insp.state_invariants
                    .iter()
                    .cloned()
                    .map(CoreValue::Str)
                    .collect(),
            ),
        ),
        (
            "state_summary".into(),
            model_summary_to_core_value(&insp.state_summary),
        ),
    ])
}

fn split_slot_path(slot_path: &str) -> Option<(String, String)> {
    if let Ok(segs) = parse_path(slot_path, "$") {
        if segs.len() < 2 {
            return None;
        }
        let last = &segs[segs.len() - 1];
        let member = match last {
            Seg::Name(n) | Seg::Key(n) => n.as_ref(),
            Seg::Idx(_) => return None,
        };
        if member == "$" {
            return None;
        }
        let inst_path = path_str(&segs[..segs.len() - 1], None);
        return Some((inst_path, member.to_string()));
    }
    let dot = slot_path.rfind('.')?;
    if dot == 0 || dot >= slot_path.len() - 1 {
        return None;
    }
    Some((
        slot_path[..dot].to_string(),
        slot_path[dot + 1..].to_string(),
    ))
}

fn normalize_candidate_runtime_path(raw_path: &str, entry: &RegisteredModelEntry) -> String {
    let strip = if entry.kind == RegisteredModelKind::Schema {
        Some("__value")
    } else {
        None
    };
    let norm = normalize_trace_path(raw_path, strip);
    if entry.kind == RegisteredModelKind::Model {
        if let Some(sole) = &entry.sole_input_name {
            if norm.starts_with("$.") {
                return format!("{sole}{}", &norm[1..]);
            }
        }
    }
    norm
}

enum ExtractedModelInputs {
    Ok(IndexMap<String, CoreInput>),
    Err(ToolErrorCode, String),
}

enum ExtractedCoreVal {
    Ok(Option<CoreValue>),
    Err(ToolErrorCode, String),
}

// ---------------- AgentWorkspace ----------------

/// Parser-free workspace managing registered models/schemas/transitions, authority policy, and hash-chained audit logs.
pub struct AgentWorkspace {
    policy_config: ResolvedAuthorityPolicy,
    models: HashMap<String, RegisteredModelEntry>,
    transitions: HashMap<String, RegisteredTransitionEntry>,
    audit: Vec<AuditRecord>,
    last_hash: String,
}

impl Default for AgentWorkspace {
    fn default() -> Self {
        Self::new(None)
    }
}

impl AgentWorkspace {
    /// Construct a new [`AgentWorkspace`] with an optional [`AuthorityPolicy`].
    pub fn new(policy: Option<AuthorityPolicy>) -> Self {
        Self {
            policy_config: resolve_policy(policy.as_ref()),
            models: HashMap::new(),
            transitions: HashMap::new(),
            audit: Vec::new(),
            last_hash: zero_hash(),
        }
    }

    /// Return a cloned snapshot of the active [`ResolvedAuthorityPolicy`].
    pub fn policy(&self) -> ResolvedAuthorityPolicy {
        self.policy_config.clone()
    }

    /// Replace/seal the active authority policy.
    pub fn set_policy(&mut self, policy: AuthorityPolicy) {
        self.policy_config = resolve_policy(Some(&policy));
    }

    /// Return an immutable snapshot of all recorded [`AuditRecord`] entries.
    pub fn audit_records(&self) -> Vec<AuditRecord> {
        self.audit.clone()
    }

    /// Verify every `prev_entry_hash` and `entry_hash` from `seq = 0`.
    pub fn verify_audit_chain(&self) -> bool {
        verify_audit_chain(&self.audit)
    }

    #[allow(clippy::too_many_arguments)]
    fn append_audit(
        &mut self,
        action: &str,
        tool: &str,
        target_id: Option<String>,
        status: &str,
        auth_code: Option<AuthErrorCode>,
        prev_artifact_sha256: Option<String>,
        artifact_sha256: Option<String>,
        args_sha256: String,
        result_ok: bool,
        rule_delta: Option<RuleDelta>,
    ) -> AuditRecord {
        let mut rec = AuditRecord {
            seq: self.audit.len(),
            action: action.to_string(),
            tool: tool.to_string(),
            target_id,
            status: status.to_string(),
            auth_code,
            prev_artifact_sha256,
            artifact_sha256,
            args_sha256,
            result_ok,
            rule_delta,
            prev_entry_hash: self.last_hash.clone(),
            entry_hash: String::new(),
        };
        let preimage = core_value_to_json(&CoreValue::Object(audit_record_preimage_entries(&rec)))
            .unwrap_or_default();
        rec.entry_hash = sha256_hex(&[&preimage]);
        self.last_hash = rec.entry_hash.clone();
        self.audit.push(rec.clone());
        rec
    }

    /// Host preload registration of a [`CompiledModel`], [`IrEnvelope`], or canonical IR JSON text.
    pub fn register_model<'a>(
        &mut self,
        id: &str,
        model_or_ir: impl Into<ModelRegistrationInput<'a>>,
        opts: Option<&RegisterArtifactOptions>,
    ) -> Result<RegisteredArtifactInfo, String> {
        if id.is_empty() {
            return Err("model id must be non-empty".to_string());
        }
        let default_src = format!("<model:{id}>");
        let source = opts
            .and_then(|o| o.source.as_deref())
            .unwrap_or(&default_src);

        let (envelope, compiled_opt) = match model_or_ir.into() {
            ModelRegistrationInput::Compiled(cm) => (cm.envelope().clone(), Some(cm.clone())),
            ModelRegistrationInput::Envelope(env) => {
                let diags = validate_ir_envelope(env, source);
                if let Some(first) = diags.first() {
                    return Err(first.message.clone());
                }
                (env.clone(), None)
            }
            ModelRegistrationInput::Json(text) => {
                let parsed = parse_ir(text, source);
                if !parsed.ok || parsed.envelope.is_none() {
                    let msg = parsed
                        .diagnostics
                        .first()
                        .map(|d| d.message.clone())
                        .unwrap_or_else(|| "invalid IR JSON".to_string());
                    return Err(msg);
                }
                (parsed.envelope.expect("checked"), None)
            }
        };

        let exts = collect_model_extensions(&envelope);
        if let Err(msg) = check_extension_policy(&exts, &self.policy_config.extension_policy) {
            return Err(format!("AUTH_EXTENSION_DENIED: {msg}"));
        }

        let canonical_ir = serialize_ir(&envelope)?;
        let contract_sha256 = sha256_hex(&[&canonical_ir]);
        if let Some(exp) = opts.and_then(|o| o.expected_sha256.as_deref()) {
            if exp != contract_sha256 {
                return Err(format!(
                    "AUTH_HASH_MISMATCH: expected {exp}, got {contract_sha256}"
                ));
            }
        }

        let compiled = match compiled_opt {
            Some(c) => c,
            None => {
                let cres = compile_model(
                    &envelope,
                    &CompileOptions {
                        allow_extensions: self
                            .policy_config
                            .extension_policy
                            .allowed_extensions
                            .clone(),
                    },
                );
                if !cres.ok || cres.model.is_none() {
                    let msg = cres
                        .diagnostics
                        .first()
                        .map(|d| d.message.clone())
                        .unwrap_or_else(|| "model compilation failed".to_string());
                    return Err(msg);
                }
                cres.model.expect("checked")
            }
        };

        let summary = compiled.inspect().clone();
        let portable = summary.portable;
        let prev_sha = self.models.get(id).map(|m| m.contract_sha256.clone());
        let entry = RegisteredModelEntry {
            id: id.to_string(),
            kind: RegisteredModelKind::Model,
            envelope,
            model: compiled,
            schema: None,
            contract_sha256: contract_sha256.clone(),
            pinned: opts.and_then(|o| o.pinned).unwrap_or(true),
            portable,
            source: opts.and_then(|o| o.source.clone()),
            member_kinds: collect_member_kind_index(&summary),
            sole_input_name: find_sole_input_name(&summary),
            summary,
        };
        self.models.insert(id.to_string(), entry);
        let args_json = core_value_to_json(&CoreValue::Object(vec![(
            "id".into(),
            CoreValue::Str(id.into()),
        )]))
        .unwrap_or_default();
        self.append_audit(
            "init_register",
            "init_register_model",
            Some(id.to_string()),
            "allowed",
            None,
            prev_sha,
            Some(contract_sha256.clone()),
            sha256_hex(&[&args_json]),
            true,
            None,
        );
        Ok(RegisteredArtifactInfo {
            id: id.to_string(),
            contract_sha256,
            portable,
        })
    }

    /// Host preload registration of a [`CompiledSchema`] or Draft 2020-12 JSON Schema [`CoreValue`].
    pub fn register_schema<'a>(
        &mut self,
        id: &str,
        schema_or_json: impl Into<SchemaRegistrationInput<'a>>,
        opts: Option<&RegisterArtifactOptions>,
    ) -> Result<RegisteredArtifactInfo, String> {
        if id.is_empty() {
            return Err("schema id must be non-empty".to_string());
        }
        let (schema_opt, model, envelope) = match schema_or_json.into() {
            SchemaRegistrationInput::Compiled(cs) => {
                (Some(cs.clone()), cs.model().clone(), cs.to_ir().clone())
            }
            SchemaRegistrationInput::JsonSchema(js) => {
                let converted = from_json_schema(
                    js,
                    Some(&FromJsonSchemaOptions {
                        module_id: Some(id.to_string()),
                        ..Default::default()
                    }),
                )
                .map_err(|e| e.message)?;
                let envelope = converted.model.envelope().clone();
                let cres = compile_model(
                    &envelope,
                    &CompileOptions {
                        allow_extensions: self
                            .policy_config
                            .extension_policy
                            .allowed_extensions
                            .clone(),
                    },
                );
                if !cres.ok || cres.model.is_none() {
                    let msg = cres
                        .diagnostics
                        .first()
                        .map(|d| d.message.clone())
                        .unwrap_or_else(|| "schema compilation failed".to_string());
                    return Err(msg);
                }
                (None, cres.model.expect("checked"), envelope)
            }
        };

        let exts = collect_model_extensions(&envelope);
        if let Err(msg) = check_extension_policy(&exts, &self.policy_config.extension_policy) {
            return Err(format!("AUTH_EXTENSION_DENIED: {msg}"));
        }

        let canonical_ir = serialize_ir(&envelope)?;
        let contract_sha256 = sha256_hex(&[&canonical_ir]);
        if let Some(exp) = opts.and_then(|o| o.expected_sha256.as_deref()) {
            if exp != contract_sha256 {
                return Err(format!(
                    "AUTH_HASH_MISMATCH: expected {exp}, got {contract_sha256}"
                ));
            }
        }

        let summary = model.inspect().clone();
        let portable = summary.portable;
        let prev_sha = self.models.get(id).map(|m| m.contract_sha256.clone());
        let entry = RegisteredModelEntry {
            id: id.to_string(),
            kind: RegisteredModelKind::Schema,
            envelope,
            model,
            schema: schema_opt,
            contract_sha256: contract_sha256.clone(),
            pinned: opts.and_then(|o| o.pinned).unwrap_or(true),
            portable,
            source: opts.and_then(|o| o.source.clone()),
            member_kinds: collect_member_kind_index(&summary),
            sole_input_name: Some("__value".to_string()),
            summary,
        };
        self.models.insert(id.to_string(), entry);
        let args_json = core_value_to_json(&CoreValue::Object(vec![(
            "id".into(),
            CoreValue::Str(id.into()),
        )]))
        .unwrap_or_default();
        self.append_audit(
            "init_register",
            "init_register_schema",
            Some(id.to_string()),
            "allowed",
            None,
            prev_sha,
            Some(contract_sha256.clone()),
            sha256_hex(&[&args_json]),
            true,
            None,
        );
        Ok(RegisteredArtifactInfo {
            id: id.to_string(),
            contract_sha256,
            portable,
        })
    }

    /// Host preload registration of a [`CompiledTransition`], [`TransitionIrEnvelope`], or JSON string.
    pub fn register_transition<'a>(
        &mut self,
        id: &str,
        tr_or_ir: impl Into<TransitionRegistrationInput<'a>>,
        opts: Option<&RegisterArtifactOptions>,
    ) -> Result<RegisteredArtifactInfo, String> {
        if id.is_empty() {
            return Err("transition id must be non-empty".to_string());
        }
        let comp_opts = TransitionCompileOptions {
            allow_extensions: self
                .policy_config
                .extension_policy
                .allowed_extensions
                .clone(),
            ..Default::default()
        };
        let (envelope, compiled) = match tr_or_ir.into() {
            TransitionRegistrationInput::Compiled(ct) => (ct.to_ir(), ct.clone()),
            TransitionRegistrationInput::Envelope(env) => {
                let ct = compile_transition(env, Some(&comp_opts)).map_err(|e| e.message)?;
                (env.clone(), ct)
            }
            TransitionRegistrationInput::Json(text) => {
                let parsed = parse_transition_ir(text, Some(&comp_opts));
                if !parsed.ok || parsed.envelope.is_none() {
                    let msg = parsed
                        .diagnostics
                        .first()
                        .map(|d| d.message.clone())
                        .unwrap_or_else(|| "invalid transition IR JSON".to_string());
                    return Err(msg);
                }
                let env = parsed.envelope.expect("checked");
                let ct = compile_transition(&env, Some(&comp_opts)).map_err(|e| e.message)?;
                (env, ct)
            }
        };

        let exts = collect_transition_extensions(&envelope);
        if let Err(msg) = check_extension_policy(&exts, &self.policy_config.extension_policy) {
            return Err(format!("AUTH_EXTENSION_DENIED: {msg}"));
        }

        let canonical_ir = serialize_transition_ir(&envelope)?;
        let contract_sha256 = sha256_hex(&[&canonical_ir]);
        if let Some(exp) = opts.and_then(|o| o.expected_sha256.as_deref()) {
            if exp != contract_sha256 {
                return Err(format!(
                    "AUTH_HASH_MISMATCH: expected {exp}, got {contract_sha256}"
                ));
            }
        }

        let portable = exts.is_empty();
        let prev_sha = self.transitions.get(id).map(|t| t.contract_sha256.clone());
        let inspection = compiled.inspect();
        let entry = RegisteredTransitionEntry {
            id: id.to_string(),
            envelope,
            compiled,
            contract_sha256: contract_sha256.clone(),
            pinned: opts.and_then(|o| o.pinned).unwrap_or(true),
            portable,
            source: opts.and_then(|o| o.source.clone()),
            inspection,
        };
        self.transitions.insert(id.to_string(), entry);
        let args_json = core_value_to_json(&CoreValue::Object(vec![(
            "id".into(),
            CoreValue::Str(id.into()),
        )]))
        .unwrap_or_default();
        self.append_audit(
            "init_register",
            "init_register_transition",
            Some(id.to_string()),
            "allowed",
            None,
            prev_sha,
            Some(contract_sha256.clone()),
            sha256_hex(&[&args_json]),
            true,
            None,
        );
        Ok(RegisteredArtifactInfo {
            id: id.to_string(),
            contract_sha256,
            portable,
        })
    }

    /// Export tool schemas formatted for MCP, OpenAI, or Anthropic as a lossless [`CoreValue`] array.
    pub fn to_tool_definitions(&self, format: ToolSchemaFormat) -> CoreValue {
        let items: Vec<CoreValue> = TOOL_SPECS
            .iter()
            .filter(|t| {
                !(matches!(
                    t.name,
                    "policy_register_model" | "policy_register_transition"
                ) && self.policy_config.rule_policy == RulePolicy::Locked
                    && !self.policy_config.advertise_locked_policy_tools)
            })
            .map(|t| {
                let schema_cv = json_to_core_value(t.input_schema_json)
                    .unwrap_or_else(|_| CoreValue::Object(Vec::new()));
                match format {
                    ToolSchemaFormat::OpenAi => CoreValue::Object(vec![
                        ("type".into(), CoreValue::Str("function".into())),
                        (
                            "function".into(),
                            CoreValue::Object(vec![
                                ("name".into(), CoreValue::Str(t.name.into())),
                                ("description".into(), CoreValue::Str(t.description.into())),
                                ("parameters".into(), schema_cv),
                            ]),
                        ),
                    ]),
                    ToolSchemaFormat::Anthropic => CoreValue::Object(vec![
                        ("name".into(), CoreValue::Str(t.name.into())),
                        ("description".into(), CoreValue::Str(t.description.into())),
                        ("input_schema".into(), schema_cv),
                    ]),
                    ToolSchemaFormat::Mcp => CoreValue::Object(vec![
                        ("name".into(), CoreValue::Str(t.name.into())),
                        ("description".into(), CoreValue::Str(t.description.into())),
                        ("inputSchema".into(), schema_cv),
                        (
                            "annotations".into(),
                            CoreValue::Object(vec![
                                ("readOnlyHint".into(), CoreValue::Bool(t.read_only_hint)),
                                (
                                    "destructiveHint".into(),
                                    CoreValue::Bool(t.destructive_hint),
                                ),
                                ("idempotentHint".into(), CoreValue::Bool(t.idempotent_hint)),
                                ("openWorldHint".into(), CoreValue::Bool(t.open_world_hint)),
                            ]),
                        ),
                    ]),
                }
            })
            .collect();
        CoreValue::Array(items)
    }

    /// Lexicographically sorted registered model/schema IDs.
    pub fn registered_model_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.models.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Lexicographically sorted registered transition IDs.
    pub fn registered_transition_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.transitions.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Read-only resource accessor backing MCP `resources/read` (`(mime_type, text)`).
    pub fn read_resource(&self, uri: &str) -> Option<(String, String)> {
        if uri == "decl://audit/log" {
            let payload = CoreValue::Object(vec![
                (
                    "chain_valid".into(),
                    CoreValue::Bool(self.verify_audit_chain()),
                ),
                (
                    "records".into(),
                    CoreValue::Array(self.audit.iter().map(audit_record_to_core_value).collect()),
                ),
            ]);
            let text = core_value_to_json(&payload).ok()?;
            return Some(("application/json".to_string(), text));
        }
        if let Some(rest) = uri.strip_prefix("decl://models/") {
            let slash = rest.rfind('/')?;
            if slash == 0 {
                return None;
            }
            let id = decode_uri_component(&rest[..slash])?;
            let leaf = &rest[slash + 1..];
            let entry = self.models.get(&id)?;
            return match leaf {
                "summary" => {
                    let payload = CoreValue::Object(vec![
                        ("model_id".into(), CoreValue::Str(entry.id.clone())),
                        ("kind".into(), CoreValue::Str(entry.kind.as_str().into())),
                        (
                            "contract_sha256".into(),
                            CoreValue::Str(entry.contract_sha256.clone()),
                        ),
                        ("pinned".into(), CoreValue::Bool(entry.pinned)),
                        ("portable".into(), CoreValue::Bool(entry.portable)),
                        (
                            "summary".into(),
                            model_summary_to_core_value(&entry.summary),
                        ),
                    ]);
                    Some((
                        "application/json".into(),
                        core_value_to_json(&payload).ok()?,
                    ))
                }
                "ir" => Some((
                    "application/json".into(),
                    serialize_ir(&entry.envelope).ok()?,
                )),
                "schema" => {
                    let opts = ToJsonSchemaOptions {
                        loss_policy: LossPolicy::Report,
                        ..Default::default()
                    };
                    let js = if let Some(s) = &entry.schema {
                        to_json_schema(s, Some(&opts)).ok()?
                    } else {
                        to_json_schema(&entry.model, Some(&opts)).ok()?
                    };
                    Some((
                        "application/schema+json".into(),
                        core_value_to_json(&js.schema).ok()?,
                    ))
                }
                _ => None,
            };
        }
        if let Some(rest) = uri.strip_prefix("decl://transitions/") {
            let slash = rest.rfind('/')?;
            if slash == 0 {
                return None;
            }
            let id = decode_uri_component(&rest[..slash])?;
            let leaf = &rest[slash + 1..];
            let entry = self.transitions.get(&id)?;
            return match leaf {
                "summary" => {
                    let payload = CoreValue::Object(vec![
                        ("transition_id".into(), CoreValue::Str(entry.id.clone())),
                        (
                            "contract_sha256".into(),
                            CoreValue::Str(entry.contract_sha256.clone()),
                        ),
                        ("pinned".into(), CoreValue::Bool(entry.pinned)),
                        ("portable".into(), CoreValue::Bool(entry.portable)),
                        (
                            "inspection".into(),
                            transition_inspection_to_core_value(&entry.envelope, &entry.inspection),
                        ),
                    ]);
                    Some((
                        "application/json".into(),
                        core_value_to_json(&payload).ok()?,
                    ))
                }
                "ir" => Some((
                    "application/json".into(),
                    serialize_transition_ir(&entry.envelope).ok()?,
                )),
                _ => None,
            };
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn make_error_result(
        &mut self,
        args_sha: &str,
        tool_label: &str,
        code: ToolErrorCode,
        message: String,
        target_id: Option<String>,
        prev_sha: Option<String>,
        artifact_sha: Option<String>,
        rule_delta: Option<RuleDelta>,
    ) -> AgentToolResult {
        let auth_code = match code {
            ToolErrorCode::Auth(ac) => Some(ac),
            _ => None,
        };
        let status = if auth_code.is_some() {
            "denied"
        } else {
            "error"
        };
        self.append_audit(
            "tool_call",
            tool_label,
            target_id,
            status,
            auth_code,
            prev_sha,
            artifact_sha,
            args_sha.to_string(),
            false,
            rule_delta.clone(),
        );
        let mut err_entries = vec![
            ("code".into(), CoreValue::Str(code.as_str().into())),
            ("message".into(), CoreValue::Str(message)),
        ];
        if let Some(rd) = rule_delta {
            err_entries.push(("rule_delta".into(), rule_delta_to_core_value(&rd)));
        }
        let payload = CoreValue::Object(vec![
            ("ok".into(), CoreValue::Bool(false)),
            ("error".into(), CoreValue::Object(err_entries)),
        ]);
        let content_json = core_value_to_json(&payload).unwrap_or_default();
        AgentToolResult {
            is_error: true,
            tool: tool_label.to_string(),
            content_core: payload,
            content_json,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_domain_result(
        &mut self,
        args_sha: &str,
        canon_tool: &str,
        payload: CoreValue,
        ok: bool,
        target_id: Option<String>,
        prev_sha: Option<String>,
        artifact_sha: Option<String>,
        rule_delta: Option<RuleDelta>,
    ) -> AgentToolResult {
        self.append_audit(
            "tool_call",
            canon_tool,
            target_id,
            "allowed",
            None,
            prev_sha,
            artifact_sha,
            args_sha.to_string(),
            ok,
            rule_delta,
        );
        let content_json = core_value_to_json(&payload).unwrap_or_default();
        AgentToolResult {
            is_error: false,
            tool: canon_tool.to_string(),
            content_core: payload,
            content_json,
        }
    }

    fn require_model_entry(
        &mut self,
        args_map: &IndexMap<String, &CoreValue>,
        args_sha: &str,
        tool: &str,
    ) -> Result<RegisteredModelEntry, AgentToolResult> {
        let Some(CoreValue::Str(id)) = args_map.get("model_id").copied() else {
            return Err(self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::InvalidArguments,
                "model_id must be a non-empty string".to_string(),
                None,
                None,
                None,
                None,
            ));
        };
        if id.is_empty() {
            return Err(self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::InvalidArguments,
                "model_id must be a non-empty string".to_string(),
                None,
                None,
                None,
                None,
            ));
        }
        match self.models.get(id).cloned() {
            Some(e) => Ok(e),
            None => Err(self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::ArtifactNotFound,
                format!("unknown model_id: {id}"),
                Some(id.clone()),
                None,
                None,
                None,
            )),
        }
    }

    fn require_transition_entry(
        &mut self,
        args_map: &IndexMap<String, &CoreValue>,
        args_sha: &str,
        tool: &str,
    ) -> Result<RegisteredTransitionEntry, AgentToolResult> {
        let Some(CoreValue::Str(id)) = args_map.get("transition_id").copied() else {
            return Err(self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::InvalidArguments,
                "transition_id must be a non-empty string".to_string(),
                None,
                None,
                None,
                None,
            ));
        };
        if id.is_empty() {
            return Err(self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::InvalidArguments,
                "transition_id must be a non-empty string".to_string(),
                None,
                None,
                None,
                None,
            ));
        }
        match self.transitions.get(id).cloned() {
            Some(e) => Ok(e),
            None => Err(self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::ArtifactNotFound,
                format!("unknown transition_id: {id}"),
                Some(id.clone()),
                None,
                None,
                None,
            )),
        }
    }

    /// Execute a tool with lossless [`CoreValue`] arguments.
    pub fn call_tool_core(&mut self, raw_name: &str, args_core: &CoreValue) -> AgentToolResult {
        let sorted_args = canonical_sort_core_value(args_core);
        let args_json = core_value_to_json(&sorted_args).unwrap_or_default();
        let args_sha = sha256_hex(&[&args_json]);

        let Some(tool) = normalize_tool_name(raw_name) else {
            return self.make_error_result(
                &args_sha,
                raw_name,
                ToolErrorCode::ToolNotFound,
                format!("unknown tool: {raw_name}"),
                None,
                None,
                None,
                None,
            );
        };
        if !matches!(args_core, CoreValue::Object(_)) {
            return self.make_error_result(
                &args_sha,
                tool,
                ToolErrorCode::InvalidArguments,
                "tool arguments must be a JSON object".to_string(),
                None,
                None,
                None,
                None,
            );
        }

        let args_map = core_obj_to_map(args_core);
        let target_id = match args_map.get("model_id").copied() {
            Some(CoreValue::Str(s)) => Some(s.clone()),
            _ => match args_map.get("transition_id").copied() {
                Some(CoreValue::Str(s)) => Some(s.clone()),
                _ => None,
            },
        };

        if let Err(msg) = check_secret_policy(args_core, &self.policy_config.secret_policy) {
            return self.make_error_result(
                &args_sha,
                tool,
                ToolErrorCode::Auth(AuthErrorCode::AuthSecretPathDenied),
                msg,
                target_id,
                None,
                None,
                None,
            );
        }

        let has_runtime_inputs = args_map.contains_key("inputs")
            || args_map.contains_key("input_json")
            || args_map.contains_key("value")
            || args_map.contains_key("value_json");
        let is_data_tool = matches!(
            tool,
            "model_validate"
                | "model_evaluate"
                | "model_explain"
                | "transition_check"
                | "transition_apply"
        ) || (tool == "model_impact" && has_runtime_inputs);

        if is_data_tool && self.policy_config.data_policy == DataPolicy::InspectOnly {
            return self.make_error_result(
                &args_sha,
                tool,
                ToolErrorCode::Auth(AuthErrorCode::AuthDataDenied),
                format!(
                    "tool '{tool}' with data execution is denied under data_policy='inspect_only'"
                ),
                target_id,
                None,
                None,
                None,
            );
        }

        match tool {
            "registry_list" => self.exec_registry_list(&args_sha, tool),
            "model_describe" => self.exec_model_describe(&args_map, &args_sha, tool),
            "model_validate" => self.exec_model_validate(&args_map, &args_sha, tool),
            "model_evaluate" => self.exec_model_evaluate(&args_map, &args_sha, tool),
            "model_explain" => self.exec_model_explain(&args_map, &args_sha, tool),
            "model_impact" => {
                self.exec_model_impact(&args_map, &args_sha, tool, has_runtime_inputs)
            }
            "transition_describe" => self.exec_transition_describe(&args_map, &args_sha, tool),
            "transition_check" => self.exec_transition_check(&args_map, &args_sha, tool),
            "transition_apply" => self.exec_transition_apply(&args_map, &args_sha, tool),
            "policy_register_model" => self.exec_policy_register_model(&args_map, &args_sha, tool),
            "policy_register_transition" => {
                self.exec_policy_register_transition(&args_map, &args_sha, tool)
            }
            "audit_log" => self.exec_audit_log(&args_map, &args_sha, tool),
            _ => unreachable!(),
        }
    }

    #[cfg(feature = "serde")]
    /// Export tool definitions directly as `serde_json::Value`.
    pub fn to_tool_definitions_serde(&self, format: ToolSchemaFormat) -> serde_json::Value {
        crate::schema::core_value_to_serde_value(&self.to_tool_definitions(format), &[])
            .expect("tool definitions are JSON-safe")
    }

    #[cfg(feature = "serde")]
    /// Execute a tool from a `serde_json::Value` argument object.
    pub fn call_tool_serde(&mut self, raw_name: &str, args: &serde_json::Value) -> AgentToolResult {
        let core_args = crate::schema::serde_value_to_core_value(args);
        self.call_tool_core(raw_name, &core_args)
    }

    #[cfg(feature = "serde")]
    /// Host preload registration of a Draft 2020-12 JSON Schema passed as `serde_json::Value`.
    pub fn register_schema_serde(
        &mut self,
        id: &str,
        schema: &serde_json::Value,
        opts: Option<&RegisterArtifactOptions>,
    ) -> Result<RegisteredArtifactInfo, String> {
        let core_schema = crate::schema::serde_value_to_core_value(schema);
        self.register_schema(id, &core_schema, opts)
    }

    fn exec_registry_list(&mut self, args_sha: &str, tool: &str) -> AgentToolResult {
        let model_items: Vec<CoreValue> = self
            .registered_model_ids()
            .into_iter()
            .map(|id| {
                let m = &self.models[&id];
                let mut entries = vec![
                    ("id".into(), CoreValue::Str(m.id.clone())),
                    ("kind".into(), CoreValue::Str(m.kind.as_str().into())),
                    (
                        "contract_sha256".into(),
                        CoreValue::Str(m.contract_sha256.clone()),
                    ),
                    ("pinned".into(), CoreValue::Bool(m.pinned)),
                    ("portable".into(), CoreValue::Bool(m.portable)),
                ];
                if let Some(src) = &m.source {
                    entries.push(("source".into(), CoreValue::Str(src.clone())));
                }
                CoreValue::Object(entries)
            })
            .collect();
        let tr_items: Vec<CoreValue> = self
            .registered_transition_ids()
            .into_iter()
            .map(|id| {
                let t = &self.transitions[&id];
                let mut entries = vec![
                    ("id".into(), CoreValue::Str(t.id.clone())),
                    (
                        "contract_sha256".into(),
                        CoreValue::Str(t.contract_sha256.clone()),
                    ),
                    ("pinned".into(), CoreValue::Bool(t.pinned)),
                    ("portable".into(), CoreValue::Bool(t.portable)),
                ];
                if let Some(src) = &t.source {
                    entries.push(("source".into(), CoreValue::Str(src.clone())));
                }
                CoreValue::Object(entries)
            })
            .collect();
        self.make_domain_result(
            args_sha,
            tool,
            CoreValue::Object(vec![
                ("ok".into(), CoreValue::Bool(true)),
                ("models".into(), CoreValue::Array(model_items)),
                ("transitions".into(), CoreValue::Array(tr_items)),
            ]),
            true,
            None,
            None,
            None,
            None,
        )
    }

    fn exec_model_describe(
        &mut self,
        args_map: &IndexMap<String, &CoreValue>,
        args_sha: &str,
        tool: &str,
    ) -> AgentToolResult {
        let entry = match self.require_model_entry(args_map, args_sha, tool) {
            Ok(e) => e,
            Err(r) => return r,
        };
        let include_json_schema = matches!(
            args_map.get("include_json_schema").copied(),
            Some(CoreValue::Bool(true))
        );
        let include_deps = !matches!(
            args_map.get("include_dependencies").copied(),
            Some(CoreValue::Bool(false))
        );

        let mut loss_policy = LossPolicy::Report;
        if let Some(lp_val) = args_map.get("loss_policy").copied() {
            let CoreValue::Str(lp) = lp_val else {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::InvalidArguments,
                    "loss_policy must be a string".to_string(),
                    Some(entry.id),
                    None,
                    Some(entry.contract_sha256),
                    None,
                );
            };
            loss_policy = match lp.as_str() {
                "annotate" | "report" => LossPolicy::Report,
                "reject" | "strict" => LossPolicy::Strict,
                "strip" | "embed" => LossPolicy::Embed,
                _ => {
                    return self.make_error_result(
                        args_sha,
                        tool,
                        ToolErrorCode::InvalidArguments,
                        format!("invalid loss_policy '{lp}'"),
                        Some(entry.id),
                        None,
                        Some(entry.contract_sha256),
                        None,
                    );
                }
            };
        }

        let mut out_entries = vec![
            ("ok".into(), CoreValue::Bool(true)),
            ("model_id".into(), CoreValue::Str(entry.id.clone())),
            ("kind".into(), CoreValue::Str(entry.kind.as_str().into())),
            (
                "contract_sha256".into(),
                CoreValue::Str(entry.contract_sha256.clone()),
            ),
            ("pinned".into(), CoreValue::Bool(entry.pinned)),
            ("portable".into(), CoreValue::Bool(entry.portable)),
            (
                "summary".into(),
                model_summary_to_core_value(&entry.summary),
            ),
        ];

        if include_deps {
            let graph = match &entry.schema {
                Some(s) => s.dependencies(),
                None => {
                    let sr = if entry.kind == RegisteredModelKind::Schema {
                        Some(StripRootSpec {
                            input_name: Some("__value".to_string()),
                            type_name: None,
                        })
                    } else {
                        None
                    };
                    entry.model.dependencies(sr.as_ref())
                }
            };
            out_entries.push(("dependency_overview".into(), build_static_overview(&graph)));
        }

        if include_json_schema {
            let js_opts = ToJsonSchemaOptions {
                loss_policy,
                ..Default::default()
            };
            let js_res = match &entry.schema {
                Some(s) => to_json_schema(s, Some(&js_opts)),
                None => to_json_schema(&entry.model, Some(&js_opts)),
            };
            match js_res {
                Ok(js) => {
                    out_entries.push(("json_schema".into(), js.schema));
                    out_entries.push((
                        "loss_report".into(),
                        CoreValue::Object(vec![
                            (
                                "fidelity".into(),
                                CoreValue::Str(js.fidelity.as_str().into()),
                            ),
                            (
                                "losses".into(),
                                CoreValue::Array(
                                    js.losses
                                        .iter()
                                        .map(|l| {
                                            CoreValue::Object(vec![
                                                (
                                                    "kind".into(),
                                                    CoreValue::Str(l.kind.as_str().into()),
                                                ),
                                                ("path".into(), CoreValue::Str(l.path.clone())),
                                                (
                                                    "construct".into(),
                                                    CoreValue::Str(l.construct.clone()),
                                                ),
                                                (
                                                    "boundary".into(),
                                                    CoreValue::Str(l.boundary.as_str().into()),
                                                ),
                                                (
                                                    "impact".into(),
                                                    CoreValue::Str(l.impact.as_str().into()),
                                                ),
                                                ("detail".into(), CoreValue::Str(l.detail.clone())),
                                            ])
                                        })
                                        .collect(),
                                ),
                            ),
                        ]),
                    ));
                }
                Err(e) => {
                    return self.make_error_result(
                        args_sha,
                        tool,
                        ToolErrorCode::InvalidArguments,
                        e.message,
                        Some(entry.id),
                        None,
                        Some(entry.contract_sha256),
                        None,
                    );
                }
            }
        }

        self.make_domain_result(
            args_sha,
            tool,
            CoreValue::Object(out_entries),
            true,
            Some(entry.id),
            None,
            Some(entry.contract_sha256),
            None,
        )
    }

    fn exec_model_validate(
        &mut self,
        args_map: &IndexMap<String, &CoreValue>,
        args_sha: &str,
        tool: &str,
    ) -> AgentToolResult {
        let entry = match self.require_model_entry(args_map, args_sha, tool) {
            Ok(e) => e,
            Err(r) => return r,
        };
        let inputs = match self.extract_core_inputs(args_map, &entry) {
            ExtractedModelInputs::Ok(inp) => inp,
            ExtractedModelInputs::Err(code, msg) => {
                return self.make_error_result(
                    args_sha,
                    tool,
                    code,
                    msg,
                    Some(entry.id),
                    None,
                    Some(entry.contract_sha256),
                    None,
                );
            }
        };
        let fail_on_warn = matches!(
            args_map.get("fail_on_warn").copied(),
            Some(CoreValue::Bool(true))
        );
        let res = entry.model.validate(&inputs);
        let strip = if entry.kind == RegisteredModelKind::Schema {
            Some("__value")
        } else {
            None
        };
        let diags: Vec<AgentDiagnostic> = res
            .diagnostics
            .iter()
            .map(|d| {
                let mut cloned = d.clone();
                cloned.path = normalize_trace_path(&d.path, strip);
                core_diag_to_agent_diag(&cloned)
            })
            .collect();
        let error_count = diags
            .iter()
            .filter(|d| d.severity == IrSeverity::Error)
            .count();
        let warning_count = diags
            .iter()
            .filter(|d| d.severity == IrSeverity::Warn)
            .count();
        let ok = error_count == 0 && (!fail_on_warn || warning_count == 0);

        let payload = CoreValue::Object(vec![
            ("ok".into(), CoreValue::Bool(ok)),
            ("model_id".into(), CoreValue::Str(entry.id.clone())),
            ("kind".into(), CoreValue::Str(entry.kind.as_str().into())),
            (
                "contract_sha256".into(),
                CoreValue::Str(entry.contract_sha256.clone()),
            ),
            ("portable".into(), CoreValue::Bool(res.portable)),
            ("fail_on_warn".into(), CoreValue::Bool(fail_on_warn)),
            (
                "error_count".into(),
                CoreValue::Int(BigInt::from(error_count)),
            ),
            (
                "warning_count".into(),
                CoreValue::Int(BigInt::from(warning_count)),
            ),
            (
                "diagnostics".into(),
                CoreValue::Array(diags.iter().map(agent_diag_to_core_value).collect()),
            ),
        ]);
        self.make_domain_result(
            args_sha,
            tool,
            payload,
            ok,
            Some(entry.id),
            None,
            Some(entry.contract_sha256),
            None,
        )
    }

    fn exec_model_evaluate(
        &mut self,
        args_map: &IndexMap<String, &CoreValue>,
        args_sha: &str,
        tool: &str,
    ) -> AgentToolResult {
        let entry = match self.require_model_entry(args_map, args_sha, tool) {
            Ok(e) => e,
            Err(r) => return r,
        };
        let inputs = match self.extract_core_inputs(args_map, &entry) {
            ExtractedModelInputs::Ok(inp) => inp,
            ExtractedModelInputs::Err(code, msg) => {
                return self.make_error_result(
                    args_sha,
                    tool,
                    code,
                    msg,
                    Some(entry.id),
                    None,
                    Some(entry.contract_sha256),
                    None,
                );
            }
        };
        let requested_outputs = match args_map.get("outputs").copied() {
            Some(CoreValue::Array(items)) => {
                let mut names = Vec::with_capacity(items.len());
                for it in items {
                    let CoreValue::Str(s) = it else {
                        return self.make_error_result(
                            args_sha,
                            tool,
                            ToolErrorCode::InvalidArguments,
                            "outputs must be an array of strings".to_string(),
                            Some(entry.id),
                            None,
                            Some(entry.contract_sha256),
                            None,
                        );
                    };
                    names.push(s.clone());
                }
                names
            }
            Some(_) => {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::InvalidArguments,
                    "outputs must be an array of strings".to_string(),
                    Some(entry.id),
                    None,
                    Some(entry.contract_sha256),
                    None,
                );
            }
            None if entry.kind == RegisteredModelKind::Schema => vec!["__value".to_string()],
            None => Vec::new(),
        };

        let eval_res = entry.model.evaluate(&EvaluateOptions {
            inputs,
            outputs: requested_outputs,
        });
        let strip = if entry.kind == RegisteredModelKind::Schema {
            Some("__value")
        } else {
            None
        };
        let diags: Vec<AgentDiagnostic> = eval_res
            .diagnostics
            .iter()
            .map(|d| {
                let mut cloned = d.clone();
                cloned.path = normalize_trace_path(&d.path, strip);
                core_diag_to_agent_diag(&cloned)
            })
            .collect();

        let mut redacted_paths_set = BTreeSet::new();
        let mut outputs_json_entries = Vec::new();
        let mut outputs_entries = Vec::new();
        let mut int_precision_loss = false;

        let mut output_keys: Vec<String> = eval_res.outputs_value.keys().cloned().collect();
        output_keys.sort();
        for out_name in output_keys {
            let out_key = if entry.kind == RegisteredModelKind::Schema && out_name == "__value" {
                "$".to_string()
            } else {
                out_name.clone()
            };
            let root_seg = if out_name == "__value" {
                "$".to_string()
            } else {
                out_name.clone()
            };
            let mut segs = vec![Seg::Name(Rc::from(root_seg.as_str()))];
            let scrubbed = redact_core_value(
                &eval_res.outputs_value[&out_name],
                &mut segs,
                &self.policy_config.secret_policy.redact_paths,
                &mut redacted_paths_set,
            );
            let json_text = if !redacted_paths_set.is_empty() {
                core_value_to_json(&scrubbed).unwrap_or_default()
            } else {
                eval_res
                    .outputs_json
                    .get(&out_name)
                    .cloned()
                    .unwrap_or_else(|| core_value_to_json(&scrubbed).unwrap_or_default())
            };
            outputs_json_entries.push((out_key.clone(), CoreValue::Str(json_text)));
            if core_value_has_int_precision_loss(&scrubbed) {
                int_precision_loss = true;
            }
            outputs_entries.push((out_key, scrubbed));
        }

        let mut out_entries = vec![
            ("ok".into(), CoreValue::Bool(eval_res.ok)),
            ("model_id".into(), CoreValue::Str(entry.id.clone())),
            ("kind".into(), CoreValue::Str(entry.kind.as_str().into())),
            (
                "contract_sha256".into(),
                CoreValue::Str(entry.contract_sha256.clone()),
            ),
            ("portable".into(), CoreValue::Bool(eval_res.portable)),
            (
                "int_precision_loss".into(),
                CoreValue::Bool(int_precision_loss),
            ),
            (
                "outputs_json".into(),
                CoreValue::Object(outputs_json_entries),
            ),
            ("outputs".into(), CoreValue::Object(outputs_entries)),
        ];
        if !redacted_paths_set.is_empty() {
            out_entries.push((
                "redacted_paths".into(),
                CoreValue::Array(redacted_paths_set.into_iter().map(CoreValue::Str).collect()),
            ));
        }
        out_entries.push((
            "diagnostics".into(),
            CoreValue::Array(diags.iter().map(agent_diag_to_core_value).collect()),
        ));
        self.make_domain_result(
            args_sha,
            tool,
            CoreValue::Object(out_entries),
            eval_res.ok,
            Some(entry.id),
            None,
            Some(entry.contract_sha256),
            None,
        )
    }

    fn exec_model_explain(
        &mut self,
        args_map: &IndexMap<String, &CoreValue>,
        args_sha: &str,
        tool: &str,
    ) -> AgentToolResult {
        let entry = match self.require_model_entry(args_map, args_sha, tool) {
            Ok(e) => e,
            Err(r) => return r,
        };
        let inputs = match self.extract_core_inputs(args_map, &entry) {
            ExtractedModelInputs::Ok(inp) => inp,
            ExtractedModelInputs::Err(code, msg) => {
                return self.make_error_result(
                    args_sha,
                    tool,
                    code,
                    msg,
                    Some(entry.id),
                    None,
                    Some(entry.contract_sha256),
                    None,
                );
            }
        };
        let target_path_filter = match args_map.get("target_path").copied() {
            Some(CoreValue::Str(s)) => Some(normalize_candidate_runtime_path(s, &entry)),
            _ => None,
        };
        let diag_id_filter = match args_map.get("diagnostic_id").copied() {
            Some(CoreValue::Str(s)) => Some(s.clone()),
            _ => None,
        };
        let max_depth = match args_map.get("max_depth").copied() {
            Some(CoreValue::Int(b)) => usize::try_from(b).unwrap_or(1).max(1),
            _ => 8,
        };

        let strip = if entry.kind == RegisteredModelKind::Schema {
            Some("__value".to_string())
        } else {
            None
        };
        let val_res = entry.model.validate(&inputs);
        let trace = entry.model.trace_dependencies(
            &inputs,
            &TraceOptions {
                strip_root: strip.clone(),
                outputs: strip.as_ref().map(|s| vec![s.clone()]),
            },
        );
        let static_graph = match &entry.schema {
            Some(s) => s.dependencies(),
            None => {
                let sr = strip.as_ref().map(|s| StripRootSpec {
                    input_name: Some(s.clone()),
                    type_name: None,
                });
                entry.model.dependencies(sr.as_ref())
            }
        };

        let (diagnostics_cv, violations_cv, editable_inputs_cv, non_editable_slots_cv) =
            build_explain_payload(
                &entry,
                &val_res.diagnostics,
                &trace,
                &static_graph,
                strip.as_deref(),
                target_path_filter.as_deref(),
                diag_id_filter.as_deref(),
                max_depth,
            );

        let payload = CoreValue::Object(vec![
            ("ok".into(), CoreValue::Bool(val_res.ok)),
            ("model_id".into(), CoreValue::Str(entry.id.clone())),
            ("kind".into(), CoreValue::Str(entry.kind.as_str().into())),
            (
                "contract_sha256".into(),
                CoreValue::Str(entry.contract_sha256.clone()),
            ),
            ("portable".into(), CoreValue::Bool(val_res.portable)),
            ("diagnostics".into(), diagnostics_cv),
            ("violations".into(), violations_cv),
            ("editable_inputs".into(), editable_inputs_cv),
            ("non_editable_slots".into(), non_editable_slots_cv),
        ]);
        self.make_domain_result(
            args_sha,
            tool,
            payload,
            val_res.ok,
            Some(entry.id),
            None,
            Some(entry.contract_sha256),
            None,
        )
    }

    fn exec_model_impact(
        &mut self,
        args_map: &IndexMap<String, &CoreValue>,
        args_sha: &str,
        tool: &str,
        has_runtime_inputs: bool,
    ) -> AgentToolResult {
        let entry = match self.require_model_entry(args_map, args_sha, tool) {
            Ok(e) => e,
            Err(r) => return r,
        };
        let changed_paths = match args_map.get("changed_paths").copied() {
            Some(CoreValue::Array(items)) => {
                let mut ps = Vec::with_capacity(items.len());
                for it in items {
                    let CoreValue::Str(s) = it else {
                        return self.make_error_result(
                            args_sha,
                            tool,
                            ToolErrorCode::InvalidArguments,
                            "changed_paths must be an array of strings".to_string(),
                            Some(entry.id),
                            None,
                            Some(entry.contract_sha256),
                            None,
                        );
                    };
                    ps.push(s.clone());
                }
                ps
            }
            Some(_) => {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::InvalidArguments,
                    "changed_paths must be an array of strings".to_string(),
                    Some(entry.id),
                    None,
                    Some(entry.contract_sha256),
                    None,
                );
            }
            None => Vec::new(),
        };
        let symbol_ids = match args_map.get("symbol_ids").copied() {
            Some(CoreValue::Array(items)) => {
                let mut ss = Vec::with_capacity(items.len());
                for it in items {
                    let CoreValue::Str(s) = it else {
                        return self.make_error_result(
                            args_sha,
                            tool,
                            ToolErrorCode::InvalidArguments,
                            "symbol_ids must be an array of strings".to_string(),
                            Some(entry.id),
                            None,
                            Some(entry.contract_sha256),
                            None,
                        );
                    };
                    ss.push(s.clone());
                }
                ss
            }
            Some(_) => {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::InvalidArguments,
                    "symbol_ids must be an array of strings".to_string(),
                    Some(entry.id),
                    None,
                    Some(entry.contract_sha256),
                    None,
                );
            }
            None => Vec::new(),
        };
        let transitive = !matches!(
            args_map.get("transitive").copied(),
            Some(CoreValue::Bool(false))
        );

        let strip = if entry.kind == RegisteredModelKind::Schema {
            Some("__value".to_string())
        } else {
            None
        };
        let static_graph = match &entry.schema {
            Some(s) => s.dependencies(),
            None => {
                let sr = strip.as_ref().map(|s| StripRootSpec {
                    input_name: Some(s.clone()),
                    type_name: None,
                });
                entry.model.dependencies(sr.as_ref())
            }
        };

        let trace = if has_runtime_inputs {
            let inputs = match self.extract_core_inputs(args_map, &entry) {
                ExtractedModelInputs::Ok(inp) => inp,
                ExtractedModelInputs::Err(code, msg) => {
                    return self.make_error_result(
                        args_sha,
                        tool,
                        code,
                        msg,
                        Some(entry.id),
                        None,
                        Some(entry.contract_sha256),
                        None,
                    );
                }
            };
            Some(entry.model.trace_dependencies(
                &inputs,
                &TraceOptions {
                    strip_root: strip.clone(),
                    outputs: strip.as_ref().map(|s| vec![s.clone()]),
                },
            ))
        } else {
            None
        };

        let impact_cv = build_impact_payload(
            &entry,
            if has_runtime_inputs {
                "runtime"
            } else {
                "static"
            },
            &static_graph,
            trace.as_ref(),
            &changed_paths,
            &symbol_ids,
            transitive,
        );
        self.make_domain_result(
            args_sha,
            tool,
            impact_cv,
            true,
            Some(entry.id),
            None,
            Some(entry.contract_sha256),
            None,
        )
    }

    fn exec_transition_describe(
        &mut self,
        args_map: &IndexMap<String, &CoreValue>,
        args_sha: &str,
        tool: &str,
    ) -> AgentToolResult {
        let entry = match self.require_transition_entry(args_map, args_sha, tool) {
            Ok(e) => e,
            Err(r) => return r,
        };
        let payload = CoreValue::Object(vec![
            ("ok".into(), CoreValue::Bool(true)),
            ("transition_id".into(), CoreValue::Str(entry.id.clone())),
            (
                "contract_sha256".into(),
                CoreValue::Str(entry.contract_sha256.clone()),
            ),
            ("pinned".into(), CoreValue::Bool(entry.pinned)),
            ("portable".into(), CoreValue::Bool(entry.portable)),
            (
                "inspection".into(),
                transition_inspection_to_core_value(&entry.envelope, &entry.inspection),
            ),
        ]);
        self.make_domain_result(
            args_sha,
            tool,
            payload,
            true,
            Some(entry.id),
            None,
            Some(entry.contract_sha256),
            None,
        )
    }

    fn exec_transition_check(
        &mut self,
        args_map: &IndexMap<String, &CoreValue>,
        args_sha: &str,
        tool: &str,
    ) -> AgentToolResult {
        let entry = match self.require_transition_entry(args_map, args_sha, tool) {
            Ok(e) => e,
            Err(r) => return r,
        };
        let op = match args_map.get("operation").copied() {
            None => "check",
            Some(CoreValue::Str(s)) => s.as_str(),
            _ => "",
        };
        if !matches!(op, "check" | "invariants" | "trace" | "merge") {
            return self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::InvalidArguments,
                "operation must be 'check' | 'invariants' | 'trace' | 'merge'".to_string(),
                Some(entry.id),
                None,
                Some(entry.contract_sha256),
                None,
            );
        }
        let tr_name = match args_map.get("transition").copied() {
            Some(CoreValue::Str(s)) => Some(s.clone()),
            _ => None,
        };
        let incremental = !matches!(
            args_map.get("incremental").copied(),
            Some(CoreValue::Bool(false))
        );
        let enforce_deterministic_match = !matches!(
            args_map.get("enforce_deterministic_match").copied(),
            Some(CoreValue::Bool(false))
        );

        if op == "invariants" {
            let before =
                match self.extract_state_or_event_core(args_map, "before", "before_json", false) {
                    ExtractedCoreVal::Ok(Some(v)) => v,
                    ExtractedCoreVal::Ok(None) => unreachable!(),
                    ExtractedCoreVal::Err(code, msg) => {
                        return self.make_error_result(
                            args_sha,
                            tool,
                            code,
                            msg,
                            Some(entry.id),
                            None,
                            Some(entry.contract_sha256),
                            None,
                        );
                    }
                };
            let after =
                match self.extract_state_or_event_core(args_map, "after", "after_json", false) {
                    ExtractedCoreVal::Ok(Some(v)) => v,
                    ExtractedCoreVal::Ok(None) => unreachable!(),
                    ExtractedCoreVal::Err(code, msg) => {
                        return self.make_error_result(
                            args_sha,
                            tool,
                            code,
                            msg,
                            Some(entry.id),
                            None,
                            Some(entry.contract_sha256),
                            None,
                        );
                    }
                };
            let res = entry.compiled.check_invariants(
                before,
                after,
                Some(&CheckInvariantsOptions {
                    incremental: Some(incremental),
                }),
            );
            let mut out_entries = vec![
                ("ok".into(), CoreValue::Bool(res.ok)),
                ("transition_id".into(), CoreValue::Str(entry.id.clone())),
                ("operation".into(), CoreValue::Str("invariants".into())),
                (
                    "contract_sha256".into(),
                    CoreValue::Str(entry.contract_sha256.clone()),
                ),
                ("portable".into(), CoreValue::Bool(res.portable)),
            ];
            if let Some(bh) = &res.before_hash {
                out_entries.push(("before_hash".into(), CoreValue::Str(bh.clone())));
            }
            if let Some(ah) = &res.after_hash {
                out_entries.push(("after_hash".into(), CoreValue::Str(ah.clone())));
            }
            if let Some(st) = res.stuttering {
                out_entries.push(("stuttering".into(), CoreValue::Bool(st)));
            }
            if let Some(d) = &res.diff {
                out_entries.push(("diff".into(), state_diff_to_core_value(d)));
            }
            out_entries.push((
                "issues".into(),
                CoreValue::Array(
                    res.issues
                        .iter()
                        .map(transition_issue_to_core_value)
                        .collect(),
                ),
            ));
            return self.make_domain_result(
                args_sha,
                tool,
                CoreValue::Object(out_entries),
                res.ok,
                Some(entry.id),
                None,
                Some(entry.contract_sha256),
                None,
            );
        }

        if op == "trace" {
            let states = match self.extract_states_array(args_map) {
                Ok(s) => s,
                Err((code, msg)) => {
                    return self.make_error_result(
                        args_sha,
                        tool,
                        code,
                        msg,
                        Some(entry.id),
                        None,
                        Some(entry.contract_sha256),
                        None,
                    );
                }
            };
            let Some(CoreValue::Array(step_items)) = args_map.get("steps").copied() else {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::InvalidArguments,
                    "trace requires steps array".to_string(),
                    Some(entry.id),
                    None,
                    Some(entry.contract_sha256),
                    None,
                );
            };
            let steps = match self.decode_trace_steps(step_items) {
                Ok(s) => s,
                Err((code, msg)) => {
                    return self.make_error_result(
                        args_sha,
                        tool,
                        code,
                        msg,
                        Some(entry.id),
                        None,
                        Some(entry.contract_sha256),
                        None,
                    );
                }
            };
            let res = entry.compiled.check_trace(
                states,
                steps,
                Some(&CheckTraceOptions {
                    incremental: Some(incremental),
                    enforce_deterministic_match: Some(enforce_deterministic_match),
                }),
            );
            let mut out_entries = vec![
                ("ok".into(), CoreValue::Bool(res.ok)),
                ("transition_id".into(), CoreValue::Str(entry.id.clone())),
                ("operation".into(), CoreValue::Str("trace".into())),
                (
                    "contract_sha256".into(),
                    CoreValue::Str(entry.contract_sha256.clone()),
                ),
                ("portable".into(), CoreValue::Bool(entry.portable)),
            ];
            if let Some(fh) = &res.final_hash {
                out_entries.push(("final_hash".into(), CoreValue::Str(fh.clone())));
            }
            out_entries.push((
                "hashes".into(),
                CoreValue::Array(res.hashes.iter().cloned().map(CoreValue::Str).collect()),
            ));
            out_entries.push(("steps".into(), encode_trace_steps(&res.steps)));
            out_entries.push((
                "issues".into(),
                CoreValue::Array(
                    res.issues
                        .iter()
                        .map(transition_issue_to_core_value)
                        .collect(),
                ),
            ));
            return self.make_domain_result(
                args_sha,
                tool,
                CoreValue::Object(out_entries),
                res.ok,
                Some(entry.id),
                None,
                Some(entry.contract_sha256),
                None,
            );
        }

        if op == "merge" {
            let base = match self.extract_state_or_event_core(args_map, "base", "base_json", false)
            {
                ExtractedCoreVal::Ok(Some(v)) => v,
                ExtractedCoreVal::Ok(None) => unreachable!(),
                ExtractedCoreVal::Err(code, msg) => {
                    return self.make_error_result(
                        args_sha,
                        tool,
                        code,
                        msg,
                        Some(entry.id),
                        None,
                        Some(entry.contract_sha256),
                        None,
                    );
                }
            };
            let left = match self.extract_state_or_event_core(args_map, "left", "left_json", false)
            {
                ExtractedCoreVal::Ok(Some(v)) => v,
                ExtractedCoreVal::Ok(None) => unreachable!(),
                ExtractedCoreVal::Err(code, msg) => {
                    return self.make_error_result(
                        args_sha,
                        tool,
                        code,
                        msg,
                        Some(entry.id),
                        None,
                        Some(entry.contract_sha256),
                        None,
                    );
                }
            };
            let right =
                match self.extract_state_or_event_core(args_map, "right", "right_json", false) {
                    ExtractedCoreVal::Ok(Some(v)) => v,
                    ExtractedCoreVal::Ok(None) => unreachable!(),
                    ExtractedCoreVal::Err(code, msg) => {
                        return self.make_error_result(
                            args_sha,
                            tool,
                            code,
                            msg,
                            Some(entry.id),
                            None,
                            Some(entry.contract_sha256),
                            None,
                        );
                    }
                };
            let raw_policy = match args_map.get("policy").copied() {
                Some(CoreValue::Str(s)) => s.as_str(),
                _ => "disjoint_entity_merge",
            };
            let merge_policy = match raw_policy {
                "fail_on_conflict" | "optimistic_serialize" => MergePolicy::OptimisticSerialize,
                "disjoint_entity_merge" => MergePolicy::DisjointEntityMerge,
                "custom_domain_resolver" => MergePolicy::CustomDomainResolver,
                other => {
                    return self.make_error_result(
                        args_sha,
                        tool,
                        ToolErrorCode::InvalidArguments,
                        format!("invalid merge policy: {other}"),
                        Some(entry.id),
                        None,
                        Some(entry.contract_sha256),
                        None,
                    );
                }
            };
            let res = entry.compiled.check_concurrent_merge(
                base,
                left,
                right,
                Some(&CheckConcurrentMergeOptions {
                    policy: Some(merge_policy),
                    incremental: Some(incremental),
                    ..Default::default()
                }),
            );
            let mut out_entries = vec![
                ("ok".into(), CoreValue::Bool(res.ok)),
                ("transition_id".into(), CoreValue::Str(entry.id.clone())),
                ("operation".into(), CoreValue::Str("merge".into())),
                (
                    "contract_sha256".into(),
                    CoreValue::Str(entry.contract_sha256.clone()),
                ),
                ("portable".into(), CoreValue::Bool(entry.portable)),
                ("policy".into(), CoreValue::Str(res.policy.as_str().into())),
            ];
            if let Some(mh) = &res.merged_hash {
                out_entries.push(("merged_hash".into(), CoreValue::Str(mh.clone())));
            }
            if let Some(ms) = &res.merged_state {
                let canon_core = entry.compiled.to_canonical_state_core_value(ms.clone());
                out_entries.push((
                    "merged_state_json".into(),
                    CoreValue::Str(core_value_to_json(&canon_core).unwrap_or_default()),
                ));
                out_entries.push(("merged_state".into(), canon_core));
            }
            out_entries.push((
                "conflicts".into(),
                CoreValue::Array(
                    res.conflicts
                        .iter()
                        .map(|c| {
                            let mut cs =
                                vec![("kind".into(), CoreValue::Str(c.kind.as_str().into()))];
                            if let Some(et) = &c.entity_type {
                                cs.push(("entity_type".into(), CoreValue::Str(et.clone())));
                            }
                            if let Some(k) = &c.key {
                                cs.push(("key".into(), CoreValue::Str(k.clone())));
                            }
                            if let Some(f) = &c.field {
                                cs.push(("field".into(), CoreValue::Str(f.clone())));
                            }
                            cs.push(("path".into(), CoreValue::Str(c.path.clone())));
                            cs.push(("decl_path".into(), CoreValue::Str(c.decl_path.clone())));
                            if let Some(bv) = &c.base {
                                cs.push(("base".into(), bv.clone()));
                            }
                            if let Some(lv) = &c.left {
                                cs.push(("left".into(), lv.clone()));
                            }
                            if let Some(rv) = &c.right {
                                cs.push(("right".into(), rv.clone()));
                            }
                            cs.push(("message".into(), CoreValue::Str(c.message.clone())));
                            CoreValue::Object(cs)
                        })
                        .collect(),
                ),
            ));
            out_entries.push((
                "issues".into(),
                CoreValue::Array(
                    res.issues
                        .iter()
                        .map(transition_issue_to_core_value)
                        .collect(),
                ),
            ));
            return self.make_domain_result(
                args_sha,
                tool,
                CoreValue::Object(out_entries),
                res.ok,
                Some(entry.id),
                None,
                Some(entry.contract_sha256),
                None,
            );
        }

        // Default operation === "check"
        let before =
            match self.extract_state_or_event_core(args_map, "before", "before_json", false) {
                ExtractedCoreVal::Ok(Some(v)) => v,
                ExtractedCoreVal::Ok(None) => unreachable!(),
                ExtractedCoreVal::Err(code, msg) => {
                    return self.make_error_result(
                        args_sha,
                        tool,
                        code,
                        msg,
                        Some(entry.id),
                        None,
                        Some(entry.contract_sha256),
                        None,
                    );
                }
            };
        let event = match self.extract_state_or_event_core(args_map, "event", "event_json", true) {
            ExtractedCoreVal::Ok(v) => v.unwrap_or_else(|| CoreValue::Object(Vec::new())),
            ExtractedCoreVal::Err(code, msg) => {
                return self.make_error_result(
                    args_sha,
                    tool,
                    code,
                    msg,
                    Some(entry.id),
                    None,
                    Some(entry.contract_sha256),
                    None,
                );
            }
        };
        let after = match self.extract_state_or_event_core(args_map, "after", "after_json", false) {
            ExtractedCoreVal::Ok(Some(v)) => v,
            ExtractedCoreVal::Ok(None) => unreachable!(),
            ExtractedCoreVal::Err(code, msg) => {
                return self.make_error_result(
                    args_sha,
                    tool,
                    code,
                    msg,
                    Some(entry.id),
                    None,
                    Some(entry.contract_sha256),
                    None,
                );
            }
        };
        let res = entry.compiled.check(
            before,
            event,
            after,
            Some(&CheckTransitionOptions {
                transition: tr_name,
                incremental: Some(incremental),
                enforce_deterministic_match: Some(enforce_deterministic_match),
            }),
        );
        let mut out_entries = vec![
            ("ok".into(), CoreValue::Bool(res.ok)),
            ("transition_id".into(), CoreValue::Str(entry.id.clone())),
            ("operation".into(), CoreValue::Str("check".into())),
            (
                "contract_sha256".into(),
                CoreValue::Str(entry.contract_sha256.clone()),
            ),
            ("portable".into(), CoreValue::Bool(res.portable)),
        ];
        if let Some(tr) = &res.transition {
            out_entries.push(("transition".into(), CoreValue::Str(tr.clone())));
        }
        if let Some(bh) = &res.before_hash {
            out_entries.push(("before_hash".into(), CoreValue::Str(bh.clone())));
        }
        if let Some(ah) = &res.after_hash {
            out_entries.push(("after_hash".into(), CoreValue::Str(ah.clone())));
        }
        if let Some(st) = res.stuttering {
            out_entries.push(("stuttering".into(), CoreValue::Bool(st)));
        }
        if let Some(d) = &res.diff {
            out_entries.push(("diff".into(), state_diff_to_core_value(d)));
        }
        out_entries.push((
            "issues".into(),
            CoreValue::Array(
                res.issues
                    .iter()
                    .map(transition_issue_to_core_value)
                    .collect(),
            ),
        ));
        self.make_domain_result(
            args_sha,
            tool,
            CoreValue::Object(out_entries),
            res.ok,
            Some(entry.id),
            None,
            Some(entry.contract_sha256),
            None,
        )
    }

    fn exec_transition_apply(
        &mut self,
        args_map: &IndexMap<String, &CoreValue>,
        args_sha: &str,
        tool: &str,
    ) -> AgentToolResult {
        let entry = match self.require_transition_entry(args_map, args_sha, tool) {
            Ok(e) => e,
            Err(r) => return r,
        };
        let op = match args_map.get("operation").copied() {
            None => "apply",
            Some(CoreValue::Str(s)) => s.as_str(),
            _ => "",
        };
        if op != "apply" && op != "simulate_trace" {
            return self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::InvalidArguments,
                "operation must be 'apply' | 'simulate_trace'".to_string(),
                Some(entry.id),
                None,
                Some(entry.contract_sha256),
                None,
            );
        }
        let before =
            match self.extract_state_or_event_core(args_map, "before", "before_json", false) {
                ExtractedCoreVal::Ok(Some(v)) => v,
                ExtractedCoreVal::Ok(None) => unreachable!(),
                ExtractedCoreVal::Err(code, msg) => {
                    return self.make_error_result(
                        args_sha,
                        tool,
                        code,
                        msg,
                        Some(entry.id),
                        None,
                        Some(entry.contract_sha256),
                        None,
                    );
                }
            };
        let incremental = !matches!(
            args_map.get("incremental").copied(),
            Some(CoreValue::Bool(false))
        );

        if op == "simulate_trace" {
            let Some(CoreValue::Array(step_items)) = args_map.get("steps").copied() else {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::InvalidArguments,
                    "simulate_trace requires steps array".to_string(),
                    Some(entry.id),
                    None,
                    Some(entry.contract_sha256),
                    None,
                );
            };
            let steps = match self.decode_trace_steps(step_items) {
                Ok(s) => s,
                Err((code, msg)) => {
                    return self.make_error_result(
                        args_sha,
                        tool,
                        code,
                        msg,
                        Some(entry.id),
                        None,
                        Some(entry.contract_sha256),
                        None,
                    );
                }
            };
            let stop_on_error = !matches!(
                args_map.get("stop_on_error").copied(),
                Some(CoreValue::Bool(false))
            );
            let max_steps = match args_map.get("max_steps").copied() {
                Some(CoreValue::Int(b)) => usize::try_from(b).ok(),
                _ => None,
            };
            let res = entry.compiled.simulate_trace(
                before,
                steps,
                Some(&SimulateTraceOptions {
                    max_steps,
                    stop_on_error: Some(stop_on_error),
                    incremental: Some(incremental),
                }),
            );
            let mut redacted_set = BTreeSet::new();
            let mut int_loss = false;
            let mut final_state_cv = None;
            if let Some(fs) = &res.final_state {
                let raw_canon = entry.compiled.to_canonical_state_core_value(fs.clone());
                let mut segs = vec![Seg::Name(Rc::from("$"))];
                let scrubbed = redact_core_value(
                    &raw_canon,
                    &mut segs,
                    &self.policy_config.secret_policy.redact_paths,
                    &mut redacted_set,
                );
                if core_value_has_int_precision_loss(&scrubbed) {
                    int_loss = true;
                }
                final_state_cv = Some(scrubbed);
            }
            let mut out_entries = vec![
                ("ok".into(), CoreValue::Bool(res.ok)),
                ("transition_id".into(), CoreValue::Str(entry.id.clone())),
                ("operation".into(), CoreValue::Str("simulate_trace".into())),
                (
                    "contract_sha256".into(),
                    CoreValue::Str(entry.contract_sha256.clone()),
                ),
                ("portable".into(), CoreValue::Bool(entry.portable)),
                ("int_precision_loss".into(), CoreValue::Bool(int_loss)),
            ];
            if let Some(fh) = &res.final_hash {
                out_entries.push(("final_hash".into(), CoreValue::Str(fh.clone())));
            }
            if let Some(fs_cv) = final_state_cv {
                out_entries.push((
                    "final_state_json".into(),
                    CoreValue::Str(core_value_to_json(&fs_cv).unwrap_or_default()),
                ));
                out_entries.push(("final_state".into(), fs_cv));
            }
            out_entries.push((
                "hashes".into(),
                CoreValue::Array(res.hashes.iter().cloned().map(CoreValue::Str).collect()),
            ));
            out_entries.push(("steps".into(), encode_trace_steps(&res.steps)));
            if !redacted_set.is_empty() {
                out_entries.push((
                    "redacted_paths".into(),
                    CoreValue::Array(redacted_set.into_iter().map(CoreValue::Str).collect()),
                ));
            }
            out_entries.push((
                "issues".into(),
                CoreValue::Array(
                    res.issues
                        .iter()
                        .map(transition_issue_to_core_value)
                        .collect(),
                ),
            ));
            return self.make_domain_result(
                args_sha,
                tool,
                CoreValue::Object(out_entries),
                res.ok,
                Some(entry.id),
                None,
                Some(entry.contract_sha256),
                None,
            );
        }

        let event = match self.extract_state_or_event_core(args_map, "event", "event_json", true) {
            ExtractedCoreVal::Ok(v) => v.unwrap_or_else(|| CoreValue::Object(Vec::new())),
            ExtractedCoreVal::Err(code, msg) => {
                return self.make_error_result(
                    args_sha,
                    tool,
                    code,
                    msg,
                    Some(entry.id),
                    None,
                    Some(entry.contract_sha256),
                    None,
                );
            }
        };
        let tr_name = match args_map.get("transition").copied() {
            Some(CoreValue::Str(s)) => Some(s.clone()),
            _ => None,
        };
        let res = entry.compiled.apply(
            before,
            event,
            Some(&crate::transition::ApplyTransitionOptions {
                transition: tr_name,
                incremental: Some(incremental),
            }),
        );
        let mut redacted_set = BTreeSet::new();
        let mut int_loss = false;
        let mut after_state_cv = None;
        if let Some(as_val) = &res.after_state {
            let raw_canon = entry.compiled.to_canonical_state_core_value(as_val.clone());
            let mut segs = vec![Seg::Name(Rc::from("$"))];
            let scrubbed = redact_core_value(
                &raw_canon,
                &mut segs,
                &self.policy_config.secret_policy.redact_paths,
                &mut redacted_set,
            );
            if core_value_has_int_precision_loss(&scrubbed) {
                int_loss = true;
            }
            after_state_cv = Some(scrubbed);
        }
        let mut out_entries = vec![
            ("ok".into(), CoreValue::Bool(res.ok)),
            ("transition_id".into(), CoreValue::Str(entry.id.clone())),
            ("operation".into(), CoreValue::Str("apply".into())),
            (
                "contract_sha256".into(),
                CoreValue::Str(entry.contract_sha256.clone()),
            ),
            ("portable".into(), CoreValue::Bool(res.portable)),
            ("int_precision_loss".into(), CoreValue::Bool(int_loss)),
        ];
        if let Some(tr) = &res.transition {
            out_entries.push(("transition".into(), CoreValue::Str(tr.clone())));
        }
        if let Some(bh) = &res.before_hash {
            out_entries.push(("before_hash".into(), CoreValue::Str(bh.clone())));
        }
        if let Some(ah) = &res.after_hash {
            out_entries.push(("after_hash".into(), CoreValue::Str(ah.clone())));
        }
        if let Some(st) = res.stuttering {
            out_entries.push(("stuttering".into(), CoreValue::Bool(st)));
        }
        if let Some(as_cv) = after_state_cv {
            out_entries.push((
                "after_state_json".into(),
                CoreValue::Str(core_value_to_json(&as_cv).unwrap_or_default()),
            ));
            out_entries.push(("after_state".into(), as_cv));
        }
        if let Some(d) = &res.diff {
            out_entries.push(("diff".into(), state_diff_to_core_value(d)));
        }
        if !redacted_set.is_empty() {
            out_entries.push((
                "redacted_paths".into(),
                CoreValue::Array(redacted_set.into_iter().map(CoreValue::Str).collect()),
            ));
        }
        out_entries.push((
            "issues".into(),
            CoreValue::Array(
                res.issues
                    .iter()
                    .map(transition_issue_to_core_value)
                    .collect(),
            ),
        ));
        self.make_domain_result(
            args_sha,
            tool,
            CoreValue::Object(out_entries),
            res.ok,
            Some(entry.id),
            None,
            Some(entry.contract_sha256),
            None,
        )
    }

    fn exec_policy_register_model(
        &mut self,
        args_map: &IndexMap<String, &CoreValue>,
        args_sha: &str,
        tool: &str,
    ) -> AgentToolResult {
        let (Some(CoreValue::Str(id)), Some(CoreValue::Str(ir_json))) = (
            args_map.get("model_id").copied(),
            args_map.get("model_ir_json").copied(),
        ) else {
            return self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::InvalidArguments,
                "policy_register_model requires string model_id and model_ir_json".to_string(),
                None,
                None,
                None,
                None,
            );
        };
        if id.is_empty() {
            return self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::InvalidArguments,
                "policy_register_model requires string model_id and model_ir_json".to_string(),
                None,
                None,
                None,
                None,
            );
        }
        let id = id.clone();
        let prev = self.models.get(&id).cloned();
        let prev_sha = prev.as_ref().map(|p| p.contract_sha256.clone());

        if self.policy_config.rule_policy == RulePolicy::Locked {
            return self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::Auth(AuthErrorCode::AuthRuleLocked),
                "rule registration is forbidden when rule_policy='locked'".to_string(),
                Some(id),
                prev_sha,
                None,
                None,
            );
        }
        if let Some(p) = &prev {
            if self.policy_config.rule_policy == RulePolicy::AppendOnly || p.pinned {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::Auth(AuthErrorCode::AuthRulePinned),
                    format!(
                        "model '{id}' is pinned and cannot be replaced under current rule_policy"
                    ),
                    Some(id),
                    Some(p.contract_sha256.clone()),
                    None,
                    None,
                );
            }
        }

        let parsed = parse_ir(ir_json, &format!("<policy:{id}>"));
        if !parsed.ok || parsed.envelope.is_none() {
            let msg = parsed
                .diagnostics
                .first()
                .map(|d| d.message.clone())
                .unwrap_or_else(|| "invalid model_ir_json".to_string());
            return self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::CompileError,
                msg,
                Some(id),
                prev_sha,
                None,
                None,
            );
        }
        let cand_env = parsed.envelope.expect("checked");
        let exts = collect_model_extensions(&cand_env);
        if let Err(msg) = check_extension_policy(&exts, &self.policy_config.extension_policy) {
            return self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::Auth(AuthErrorCode::AuthExtensionDenied),
                msg,
                Some(id),
                prev_sha,
                None,
                None,
            );
        }

        let canon_json = match serialize_ir(&cand_env) {
            Ok(j) => j,
            Err(e) => {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::CompileError,
                    e,
                    Some(id),
                    prev_sha,
                    None,
                    None,
                );
            }
        };
        let new_sha = sha256_hex(&[&canon_json]);
        if let Some(exp_val) = args_map.get("expected_sha256").copied() {
            let CoreValue::Str(exp) = exp_val else {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::InvalidArguments,
                    "expected_sha256 must be a string".to_string(),
                    Some(id),
                    None,
                    None,
                    None,
                );
            };
            if exp != &new_sha {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::Auth(AuthErrorCode::AuthHashMismatch),
                    format!("expected_sha256 {exp} did not match compiled digest {new_sha}"),
                    Some(id),
                    prev_sha,
                    Some(new_sha),
                    None,
                );
            }
        }

        let comp_res = compile_model(
            &cand_env,
            &CompileOptions {
                allow_extensions: self
                    .policy_config
                    .extension_policy
                    .allowed_extensions
                    .clone(),
            },
        );
        if !comp_res.ok || comp_res.model.is_none() {
            let msg = comp_res
                .diagnostics
                .first()
                .map(|d| d.message.clone())
                .unwrap_or_else(|| "model compilation failed".to_string());
            return self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::CompileError,
                msg,
                Some(id),
                prev_sha,
                None,
                None,
            );
        }
        let compiled_model = comp_res.model.expect("checked");

        let mut rule_delta = None;
        if let Some(p) = &prev {
            let delta = compute_model_rule_delta(&p.envelope, &cand_env);
            if self.policy_config.forbid_rule_weakening && delta.rule_weakened {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::Auth(AuthErrorCode::AuthRuleWeakened),
                    format!("model update for '{id}' weakens validation rules and was rejected"),
                    Some(id),
                    Some(p.contract_sha256.clone()),
                    Some(new_sha),
                    Some(delta),
                );
            }
            rule_delta = Some(delta);
        }

        let next_pinned = matches!(args_map.get("pinned").copied(), Some(CoreValue::Bool(true)));
        let summary = compiled_model.inspect().clone();
        let portable = summary.portable;
        self.models.insert(
            id.clone(),
            RegisteredModelEntry {
                id: id.clone(),
                kind: RegisteredModelKind::Model,
                envelope: cand_env,
                model: compiled_model,
                schema: None,
                contract_sha256: new_sha.clone(),
                pinned: next_pinned,
                portable,
                source: None,
                member_kinds: collect_member_kind_index(&summary),
                sole_input_name: find_sole_input_name(&summary),
                summary,
            },
        );
        let mut out_entries = vec![
            ("ok".into(), CoreValue::Bool(true)),
            ("id".into(), CoreValue::Str(id.clone())),
            ("kind".into(), CoreValue::Str("model".into())),
            ("replaced".into(), CoreValue::Bool(prev.is_some())),
            ("contract_sha256".into(), CoreValue::Str(new_sha.clone())),
            ("pinned".into(), CoreValue::Bool(next_pinned)),
            ("portable".into(), CoreValue::Bool(portable)),
        ];
        if let Some(rd) = &rule_delta {
            out_entries.push(("rule_delta".into(), rule_delta_to_core_value(rd)));
        }
        self.make_domain_result(
            args_sha,
            tool,
            CoreValue::Object(out_entries),
            true,
            Some(id),
            prev_sha,
            Some(new_sha),
            rule_delta,
        )
    }

    fn exec_policy_register_transition(
        &mut self,
        args_map: &IndexMap<String, &CoreValue>,
        args_sha: &str,
        tool: &str,
    ) -> AgentToolResult {
        let (Some(CoreValue::Str(id)), Some(CoreValue::Str(tr_json))) = (
            args_map.get("transition_id").copied(),
            args_map.get("transition_ir_json").copied(),
        ) else {
            return self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::InvalidArguments,
                "policy_register_transition requires string transition_id and transition_ir_json"
                    .to_string(),
                None,
                None,
                None,
                None,
            );
        };
        if id.is_empty() {
            return self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::InvalidArguments,
                "policy_register_transition requires string transition_id and transition_ir_json"
                    .to_string(),
                None,
                None,
                None,
                None,
            );
        }
        let id = id.clone();
        let prev = self.transitions.get(&id).cloned();
        let prev_sha = prev.as_ref().map(|p| p.contract_sha256.clone());

        if self.policy_config.rule_policy == RulePolicy::Locked {
            return self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::Auth(AuthErrorCode::AuthRuleLocked),
                "rule registration is forbidden when rule_policy='locked'".to_string(),
                Some(id),
                prev_sha,
                None,
                None,
            );
        }
        if let Some(p) = &prev {
            if self.policy_config.rule_policy == RulePolicy::AppendOnly || p.pinned {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::Auth(AuthErrorCode::AuthRulePinned),
                    format!(
                        "transition '{id}' is pinned and cannot be replaced under current rule_policy"
                    ),
                    Some(id),
                    Some(p.contract_sha256.clone()),
                    None,
                    None,
                );
            }
        }

        // Pre-scan raw extensions so disallowed extensions return AUTH_EXTENSION_DENIED cleanly.
        if let Ok(raw_val) = json_to_core_value(tr_json) {
            let mut raw_exts = Vec::new();
            let push_str_arr = |v: &CoreValue, out: &mut Vec<String>| {
                if let CoreValue::Array(items) = v {
                    for it in items {
                        if let CoreValue::Str(s) = it {
                            out.push(s.clone());
                        }
                    }
                }
            };
            if let Some(ex) = core_obj_get(&raw_val, "extensions") {
                push_str_arr(ex, &mut raw_exts);
            }
            if let Some(sm) = core_obj_get(&raw_val, "state_model") {
                if let Some(ex) = core_obj_get(sm, "extensions") {
                    push_str_arr(ex, &mut raw_exts);
                }
            }
            if let Some(em) = core_obj_get(&raw_val, "event_model") {
                if let Some(ex) = core_obj_get(em, "extensions") {
                    push_str_arr(ex, &mut raw_exts);
                }
            }
            let dedup = dedupe_sorted(&raw_exts);
            if let Err(msg) = check_extension_policy(&dedup, &self.policy_config.extension_policy) {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::Auth(AuthErrorCode::AuthExtensionDenied),
                    msg,
                    Some(id),
                    prev_sha,
                    None,
                    None,
                );
            }
        }

        let comp_opts = TransitionCompileOptions {
            allow_extensions: self
                .policy_config
                .extension_policy
                .allowed_extensions
                .clone(),
            ..Default::default()
        };
        let parsed = parse_transition_ir(tr_json, Some(&comp_opts));
        if !parsed.ok || parsed.envelope.is_none() {
            let msg = parsed
                .diagnostics
                .first()
                .map(|d| d.message.clone())
                .unwrap_or_else(|| "invalid transition_ir_json".to_string());
            return self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::CompileError,
                msg,
                Some(id),
                prev_sha,
                None,
                None,
            );
        }
        let cand_env = parsed.envelope.expect("checked");
        let all_exts = collect_transition_extensions(&cand_env);
        if let Err(msg) = check_extension_policy(&all_exts, &self.policy_config.extension_policy) {
            return self.make_error_result(
                args_sha,
                tool,
                ToolErrorCode::Auth(AuthErrorCode::AuthExtensionDenied),
                msg,
                Some(id),
                prev_sha,
                None,
                None,
            );
        }

        let canon_json = match serialize_transition_ir(&cand_env) {
            Ok(j) => j,
            Err(e) => {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::CompileError,
                    e,
                    Some(id),
                    prev_sha,
                    None,
                    None,
                );
            }
        };
        let new_sha = sha256_hex(&[&canon_json]);
        if let Some(exp_val) = args_map.get("expected_sha256").copied() {
            let CoreValue::Str(exp) = exp_val else {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::InvalidArguments,
                    "expected_sha256 must be a string".to_string(),
                    Some(id),
                    None,
                    None,
                    None,
                );
            };
            if exp != &new_sha {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::Auth(AuthErrorCode::AuthHashMismatch),
                    format!("expected_sha256 {exp} did not match compiled digest {new_sha}"),
                    Some(id),
                    prev_sha,
                    Some(new_sha),
                    None,
                );
            }
        }

        let compiled = match compile_transition(&cand_env, Some(&comp_opts)) {
            Ok(ct) => ct,
            Err(e) => {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::CompileError,
                    e.message,
                    Some(id),
                    prev_sha,
                    None,
                    None,
                );
            }
        };

        let mut rule_delta = None;
        if let Some(p) = &prev {
            let delta = compute_transition_rule_delta(&p.envelope, &cand_env);
            if self.policy_config.forbid_rule_weakening && delta.rule_weakened {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::Auth(AuthErrorCode::AuthRuleWeakened),
                    format!(
                        "transition update for '{id}' weakens validation/transition rules and was rejected"
                    ),
                    Some(id),
                    Some(p.contract_sha256.clone()),
                    Some(new_sha),
                    Some(delta),
                );
            }
            rule_delta = Some(delta);
        }

        let next_pinned = matches!(args_map.get("pinned").copied(), Some(CoreValue::Bool(true)));
        let portable = all_exts.is_empty();
        let inspection = compiled.inspect();
        self.transitions.insert(
            id.clone(),
            RegisteredTransitionEntry {
                id: id.clone(),
                envelope: cand_env,
                compiled,
                contract_sha256: new_sha.clone(),
                pinned: next_pinned,
                portable,
                source: None,
                inspection,
            },
        );
        let mut out_entries = vec![
            ("ok".into(), CoreValue::Bool(true)),
            ("id".into(), CoreValue::Str(id.clone())),
            ("kind".into(), CoreValue::Str("transition".into())),
            ("replaced".into(), CoreValue::Bool(prev.is_some())),
            ("contract_sha256".into(), CoreValue::Str(new_sha.clone())),
            ("pinned".into(), CoreValue::Bool(next_pinned)),
            ("portable".into(), CoreValue::Bool(portable)),
        ];
        if let Some(rd) = &rule_delta {
            out_entries.push(("rule_delta".into(), rule_delta_to_core_value(rd)));
        }
        self.make_domain_result(
            args_sha,
            tool,
            CoreValue::Object(out_entries),
            true,
            Some(id),
            prev_sha,
            Some(new_sha),
            rule_delta,
        )
    }

    fn exec_audit_log(
        &mut self,
        args_map: &IndexMap<String, &CoreValue>,
        args_sha: &str,
        tool: &str,
    ) -> AgentToolResult {
        let since_seq = match args_map.get("since_seq").copied() {
            None => 0usize,
            Some(CoreValue::Int(b)) => match usize::try_from(b) {
                Ok(n) => n,
                Err(_) => {
                    return self.make_error_result(
                        args_sha,
                        tool,
                        ToolErrorCode::InvalidArguments,
                        "since_seq must be a non-negative integer".to_string(),
                        None,
                        None,
                        None,
                        None,
                    );
                }
            },
            Some(_) => {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::InvalidArguments,
                    "since_seq must be a non-negative integer".to_string(),
                    None,
                    None,
                    None,
                    None,
                );
            }
        };
        let limit = match args_map.get("limit").copied() {
            None => None,
            Some(CoreValue::Int(b)) => match usize::try_from(b) {
                Ok(n) if n >= 1 => Some(n),
                _ => {
                    return self.make_error_result(
                        args_sha,
                        tool,
                        ToolErrorCode::InvalidArguments,
                        "limit must be a positive integer".to_string(),
                        None,
                        None,
                        None,
                        None,
                    );
                }
            },
            Some(_) => {
                return self.make_error_result(
                    args_sha,
                    tool,
                    ToolErrorCode::InvalidArguments,
                    "limit must be a positive integer".to_string(),
                    None,
                    None,
                    None,
                    None,
                );
            }
        };

        let filtered: Vec<CoreValue> = self
            .audit
            .iter()
            .filter(|r| r.seq >= since_seq)
            .take(limit.unwrap_or(usize::MAX))
            .map(audit_record_to_core_value)
            .collect();
        let allowed_count = self.audit.iter().filter(|r| r.status == "allowed").count();
        let denied_count = self.audit.iter().filter(|r| r.status == "denied").count();
        let error_count = self.audit.iter().filter(|r| r.status == "error").count();
        let payload = CoreValue::Object(vec![
            ("ok".into(), CoreValue::Bool(true)),
            (
                "chain_valid".into(),
                CoreValue::Bool(self.verify_audit_chain()),
            ),
            (
                "total_count".into(),
                CoreValue::Int(BigInt::from(self.audit.len())),
            ),
            (
                "allowed_count".into(),
                CoreValue::Int(BigInt::from(allowed_count)),
            ),
            (
                "denied_count".into(),
                CoreValue::Int(BigInt::from(denied_count)),
            ),
            (
                "error_count".into(),
                CoreValue::Int(BigInt::from(error_count)),
            ),
            ("records".into(), CoreValue::Array(filtered)),
        ]);
        self.make_domain_result(args_sha, tool, payload, true, None, None, None, None)
    }

    // ---------------- argument decoding Helpers ----------------

    fn extract_core_inputs(
        &self,
        args_map: &IndexMap<String, &CoreValue>,
        entry: &RegisteredModelEntry,
    ) -> ExtractedModelInputs {
        let mut out = IndexMap::new();
        if let Some(inputs_arg) = args_map.get("inputs").copied() {
            let CoreValue::Object(entries) = inputs_arg else {
                return ExtractedModelInputs::Err(
                    ToolErrorCode::InvalidArguments,
                    "inputs must be an object".to_string(),
                );
            };
            for (k, v) in entries {
                out.insert(k.clone(), CoreInput::Value(v.clone()));
            }
        }
        if let Some(ij_arg) = args_map.get("input_json").copied() {
            let CoreValue::Object(entries) = ij_arg else {
                return ExtractedModelInputs::Err(
                    ToolErrorCode::InvalidArguments,
                    "input_json must be an object of JSON strings".to_string(),
                );
            };
            for (k, v) in entries {
                let CoreValue::Str(s) = v else {
                    return ExtractedModelInputs::Err(
                        ToolErrorCode::InvalidArguments,
                        format!("input_json.{k} must be a JSON string"),
                    );
                };
                out.insert(k.clone(), CoreInput::Json(s.clone()));
            }
        }
        let val_arg = args_map.get("value").copied();
        let val_json_arg = args_map.get("value_json").copied();
        if val_arg.is_some() || val_json_arg.is_some() {
            if let Some(vj) = val_json_arg {
                if !matches!(vj, CoreValue::Str(_)) {
                    return ExtractedModelInputs::Err(
                        ToolErrorCode::InvalidArguments,
                        "value_json must be a JSON string".to_string(),
                    );
                }
            }
            let target_key = if entry.kind == RegisteredModelKind::Schema {
                Some("__value".to_string())
            } else {
                entry.sole_input_name.clone()
            };
            let Some(tk) = target_key else {
                return ExtractedModelInputs::Err(
                    ToolErrorCode::InvalidArguments,
                    format!(
                        "model '{}' does not have a single unique input; pass inputs/input_json map instead",
                        entry.id
                    ),
                );
            };
            let ci = if let Some(CoreValue::Str(s)) = val_json_arg {
                CoreInput::Json(s.clone())
            } else {
                CoreInput::Value(val_arg.expect("checked").clone())
            };
            out.insert(tk, ci);
        }
        ExtractedModelInputs::Ok(out)
    }

    fn extract_state_or_event_core(
        &self,
        args_map: &IndexMap<String, &CoreValue>,
        val_key: &str,
        json_key: &str,
        optional: bool,
    ) -> ExtractedCoreVal {
        if let Some(j) = args_map.get(json_key).copied() {
            let CoreValue::Str(s) = j else {
                return ExtractedCoreVal::Err(
                    ToolErrorCode::InvalidArguments,
                    format!("{json_key} must be a JSON string"),
                );
            };
            return match json_to_core_value(s) {
                Ok(v) => ExtractedCoreVal::Ok(Some(v)),
                Err(e) => ExtractedCoreVal::Err(
                    ToolErrorCode::InvalidArguments,
                    format!("{json_key} is not valid JSON: {e}"),
                ),
            };
        }
        if let Some(v) = args_map.get(val_key).copied() {
            return ExtractedCoreVal::Ok(Some(v.clone()));
        }
        if optional {
            return ExtractedCoreVal::Ok(None);
        }
        ExtractedCoreVal::Err(
            ToolErrorCode::InvalidArguments,
            format!("missing required argument {val_key} or {json_key}"),
        )
    }

    fn extract_states_array(
        &self,
        args_map: &IndexMap<String, &CoreValue>,
    ) -> Result<Vec<CoreValue>, (ToolErrorCode, String)> {
        if let Some(sj) = args_map.get("states_json").copied() {
            let CoreValue::Array(items) = sj else {
                return Err((
                    ToolErrorCode::InvalidArguments,
                    "states_json must be an array of JSON strings".to_string(),
                ));
            };
            let mut states = Vec::with_capacity(items.len());
            for (i, it) in items.iter().enumerate() {
                let CoreValue::Str(s) = it else {
                    return Err((
                        ToolErrorCode::InvalidArguments,
                        "states_json must be an array of JSON strings".to_string(),
                    ));
                };
                match json_to_core_value(s) {
                    Ok(cv) => states.push(cv),
                    Err(e) => {
                        return Err((
                            ToolErrorCode::InvalidArguments,
                            format!("states_json[{i}] is invalid JSON: {e}"),
                        ));
                    }
                }
            }
            return Ok(states);
        }
        if let Some(CoreValue::Array(items)) = args_map.get("states").copied() {
            return Ok(items.clone());
        }
        Err((
            ToolErrorCode::InvalidArguments,
            "trace requires states or states_json array".to_string(),
        ))
    }

    fn decode_trace_steps(
        &self,
        items: &[CoreValue],
    ) -> Result<Vec<TraceStepInput>, (ToolErrorCode, String)> {
        let mut steps = Vec::with_capacity(items.len());
        for (i, it) in items.iter().enumerate() {
            if !matches!(it, CoreValue::Object(_)) {
                return Err((
                    ToolErrorCode::InvalidArguments,
                    format!("steps[{i}] must be a JSON object"),
                ));
            }
            let m = core_obj_to_map(it);
            let ev_json = m.get("event_json").copied();
            let ev_val = m.get("event").copied();
            let tr_val = m.get("transition").copied();
            if ev_json.is_some() || ev_val.is_some() || tr_val.is_some() {
                let mut ev_core = ev_val.cloned();
                if let Some(ej) = ev_json {
                    let CoreValue::Str(s) = ej else {
                        return Err((
                            ToolErrorCode::InvalidArguments,
                            format!("steps[{i}].event_json must be a JSON string"),
                        ));
                    };
                    ev_core = Some(json_to_core_value(s).map_err(|e| {
                        (
                            ToolErrorCode::InvalidArguments,
                            format!("steps[{i}].event_json is invalid JSON: {e}"),
                        )
                    })?);
                }
                steps.push(TraceStepInput {
                    event: ev_core.unwrap_or_else(|| CoreValue::Object(Vec::new())),
                    transition: match tr_val {
                        Some(CoreValue::Str(s)) => Some(s.clone()),
                        _ => None,
                    },
                });
            } else {
                steps.push(TraceStepInput {
                    event: it.clone(),
                    transition: None,
                });
            }
        }
        Ok(steps)
    }
}

fn encode_trace_steps(steps: &[crate::transition::TraceStepResult]) -> CoreValue {
    CoreValue::Array(
        steps
            .iter()
            .map(|s| {
                let mut entries = vec![
                    ("index".into(), CoreValue::Int(BigInt::from(s.index))),
                    ("ok".into(), CoreValue::Bool(s.ok)),
                ];
                if let Some(tr) = &s.transition {
                    entries.push(("transition".into(), CoreValue::Str(tr.clone())));
                }
                if let Some(bh) = &s.before_hash {
                    entries.push(("before_hash".into(), CoreValue::Str(bh.clone())));
                }
                if let Some(ah) = &s.after_hash {
                    entries.push(("after_hash".into(), CoreValue::Str(ah.clone())));
                }
                if let Some(st) = s.stuttering {
                    entries.push(("stuttering".into(), CoreValue::Bool(st)));
                }
                if let Some(d) = &s.diff {
                    entries.push(("diff".into(), state_diff_to_core_value(d)));
                }
                entries.push((
                    "issues".into(),
                    CoreValue::Array(
                        s.issues
                            .iter()
                            .map(transition_issue_to_core_value)
                            .collect(),
                    ),
                ));
                CoreValue::Object(entries)
            })
            .collect(),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_explain_payload(
    entry: &RegisteredModelEntry,
    raw_diags: &[CoreDiagnostic],
    trace: &RuntimeDependencyTrace,
    static_graph: &StaticDependencyGraph,
    strip: Option<&str>,
    target_path_filter: Option<&str>,
    diag_id_filter: Option<&str>,
    max_depth: usize,
) -> (CoreValue, CoreValue, CoreValue, CoreValue) {
    let inst_by_path: HashMap<&str, &crate::core_model::RuntimeInstanceNode> = trace
        .instances
        .iter()
        .map(|i| (i.path.as_str(), i))
        .collect();
    let constraints_by_id: HashMap<&str, &crate::core_model::RuntimeConstraintStatus> = trace
        .constraints
        .iter()
        .map(|c| (c.id.as_str(), c))
        .collect();

    let constraint_matches_diag_id = |c_name: &str, c_id: &str, diag_id: Option<&str>| -> bool {
        match diag_id {
            None => true,
            Some(did) => {
                c_name == did
                    || c_id.ends_with(&format!("#{did}"))
                    || did.ends_with(&format!(".{c_name}"))
            }
        }
    };

    let diags: Vec<AgentDiagnostic> = raw_diags
        .iter()
        .map(|d| {
            let norm_path = normalize_trace_path(&d.path, strip);
            let matched = trace.constraints.iter().find(|c| {
                c.instance == norm_path
                    && constraint_matches_diag_id(&c.name, &c.id, d.id.as_deref())
            });
            let mut cloned = d.clone();
            cloned.path = norm_path;
            let mut ad = core_diag_to_agent_diag(&cloned);
            ad.rule_node_id = matched.map(|m| m.id.clone());
            ad
        })
        .collect();

    let filtered_diags: Vec<&AgentDiagnostic> = diags
        .iter()
        .filter(|d| {
            if let Some(tp) = target_path_filter {
                if d.path != tp && !d.path.starts_with(&format!("{tp}.")) {
                    return false;
                }
            }
            if let Some(did) = diag_id_filter {
                let id_ok = d.id.as_deref() == Some(did)
                    || d.rule_node_id.as_deref() == Some(did)
                    || d.id
                        .as_deref()
                        .is_some_and(|x| x.ends_with(&format!(".{did}")))
                    || d.rule_node_id
                        .as_deref()
                        .is_some_and(|x| x.ends_with(&format!("#{did}")));
                if !id_ok {
                    return false;
                }
            }
            true
        })
        .collect();

    struct EditableSlot {
        path: String,
        type_name: String,
        member: String,
        member_kind: &'static str,
        reason: String,
    }
    struct NonEditableSlot {
        path: String,
        type_name: String,
        member: String,
        member_kind: &'static str,
    }

    let mut editable_map: HashMap<String, EditableSlot> = HashMap::new();
    let mut non_editable_map: HashMap<String, NonEditableSlot> = HashMap::new();

    let classify_slot = |slot_key: &str| -> Option<(String, String, String, &'static str)> {
        let (inst_path, member) = split_slot_path(slot_key)?;
        let inst = inst_by_path.get(inst_path.as_str())?;
        let type_name = inst.type_name.as_ref()?;
        let mk = entry.member_kinds.get(type_name)?.get(&member)?;
        Some((inst_path, type_name.clone(), member, *mk))
    };

    let mut collect_editable_slice = |seed_keys: Vec<String>, reason: &str| {
        let mut visited = HashSet::new();
        let mut queue: std::collections::VecDeque<(String, usize)> =
            seed_keys.into_iter().map(|k| (k, 0)).collect();
        while let Some((key, depth)) = queue.pop_front() {
            if depth > max_depth || !visited.insert(key.clone()) {
                continue;
            }
            if let Some((_, type_name, member, kind)) = classify_slot(&key) {
                if kind == "derived" || kind == "hidden" {
                    non_editable_map
                        .entry(key.clone())
                        .or_insert(NonEditableSlot {
                            path: key.clone(),
                            type_name,
                            member,
                            member_kind: kind,
                        });
                } else {
                    editable_map.entry(key.clone()).or_insert(EditableSlot {
                        path: key.clone(),
                        type_name,
                        member,
                        member_kind: kind,
                        reason: reason.to_string(),
                    });
                }
            }
            if let Some(deps) = trace.forward.get(&key) {
                for dep in deps {
                    if !visited.contains(dep) {
                        queue.push_back((dep.clone(), depth + 1));
                    }
                }
            }
        }
    };

    let mut violations_cv = Vec::new();
    for d in filtered_diags {
        let matched_constraint = d
            .rule_node_id
            .as_deref()
            .and_then(|rnid| constraints_by_id.get(rnid).copied())
            .or_else(|| {
                trace.constraints.iter().find(|c| {
                    c.status == "failed"
                        && c.instance == d.path
                        && constraint_matches_diag_id(&c.name, &c.id, d.id.as_deref())
                })
            });
        let inst_path = matched_constraint
            .map(|c| c.instance.as_str())
            .unwrap_or(d.path.as_str());
        let reads: Vec<String> = matched_constraint
            .map(|c| c.reads.clone())
            .or_else(|| trace.forward.get(&d.path).cloned())
            .unwrap_or_default();

        let mut ref_edge_map: HashMap<String, RuntimeRefEdge> = HashMap::new();
        let mut add_ref = |r: &RuntimeRefEdge| {
            let k = format!("{}\0{}\0{}", r.from, r.slot_path, r.to);
            ref_edge_map.insert(k, r.clone());
        };
        if let Some(inb) = trace.inbound_refs.get(inst_path) {
            for r in inb {
                add_ref(r);
            }
        }
        if let Some(outb) = trace.outbound_refs.get(inst_path) {
            for r in outb {
                add_ref(r);
            }
        }
        for r in &trace.refs {
            if r.slot_path == d.path || r.from == inst_path || r.to == inst_path {
                add_ref(r);
            }
        }
        let mut ref_edges: Vec<RuntimeRefEdge> = ref_edge_map.into_values().collect();
        ref_edges.sort_by(|a, b| {
            a.from
                .cmp(&b.from)
                .then_with(|| a.slot_path.cmp(&b.slot_path))
                .then_with(|| a.to.cmp(&b.to))
        });

        let rule_id = matched_constraint
            .map(|c| c.id.as_str())
            .or(d.id.as_deref())
            .unwrap_or(d.path.as_str());
        let upstream_deps: Vec<String> = matched_constraint
            .and_then(|c| trace.forward_transitive.get(&c.id).cloned())
            .or_else(|| trace.forward_transitive.get(&d.path).cloned())
            .unwrap_or_default();
        let inst_node = inst_by_path.get(inst_path).copied();
        let static_symbol_key = inst_node.and_then(|n| {
            n.type_name.as_ref().map(|tn| match matched_constraint {
                Some(mc) => format!("{tn}#{}", mc.name),
                None => tn.clone(),
            })
        });
        let mut downstream_raw = trace
            .reverse_transitive
            .get(inst_path)
            .cloned()
            .unwrap_or_default();
        if let Some(ssk) = &static_symbol_key {
            if let Some(extra) = static_graph.reverse_transitive.get(ssk) {
                downstream_raw.extend(extra.iter().cloned());
            }
        }
        let downstream_deps = dedupe_sorted(&downstream_raw);

        let mut seed_keys = Vec::new();
        if let Some(mc) = matched_constraint {
            seed_keys.push(mc.id.clone());
        }
        seed_keys.push(d.path.clone());
        seed_keys.extend(reads.iter().cloned());
        for r in &ref_edges {
            seed_keys.push(r.slot_path.clone());
        }
        let reason_text = match &d.code {
            Some(c) => format!("{c}: {}", d.message),
            None => d.message.clone(),
        };
        collect_editable_slice(seed_keys, &reason_text);

        let mut v_entries = vec![
            ("diagnostic".into(), agent_diag_to_core_value(d)),
            ("rule_node_id".into(), CoreValue::Str(rule_id.to_string())),
            (
                "instance_path".into(),
                CoreValue::Str(inst_path.to_string()),
            ),
        ];
        if let Some(mc) = matched_constraint {
            v_entries.push(("constraint_name".into(), CoreValue::Str(mc.name.clone())));
        }
        v_entries.extend([
            (
                "severity".into(),
                CoreValue::Str(d.severity.as_str().into()),
            ),
            (
                "reads".into(),
                CoreValue::Array(reads.into_iter().map(CoreValue::Str).collect()),
            ),
            (
                "ref_edges".into(),
                CoreValue::Array(ref_edges.iter().map(ref_edge_to_core_value).collect()),
            ),
            (
                "upstream_deps".into(),
                CoreValue::Array(upstream_deps.into_iter().map(CoreValue::Str).collect()),
            ),
            (
                "downstream_dependents".into(),
                CoreValue::Array(downstream_deps.into_iter().map(CoreValue::Str).collect()),
            ),
        ]);
        violations_cv.push(CoreValue::Object(v_entries));
    }

    let mut editable_list: Vec<EditableSlot> = editable_map.into_values().collect();
    editable_list.sort_by(|a, b| a.path.cmp(&b.path));
    let mut non_editable_list: Vec<NonEditableSlot> = non_editable_map.into_values().collect();
    non_editable_list.sort_by(|a, b| a.path.cmp(&b.path));

    (
        CoreValue::Array(diags.iter().map(agent_diag_to_core_value).collect()),
        CoreValue::Array(violations_cv),
        CoreValue::Array(
            editable_list
                .into_iter()
                .map(|e| {
                    CoreValue::Object(vec![
                        ("path".into(), CoreValue::Str(e.path)),
                        ("type_name".into(), CoreValue::Str(e.type_name)),
                        ("member".into(), CoreValue::Str(e.member)),
                        ("member_kind".into(), CoreValue::Str(e.member_kind.into())),
                        ("reason".into(), CoreValue::Str(e.reason)),
                    ])
                })
                .collect(),
        ),
        CoreValue::Array(
            non_editable_list
                .into_iter()
                .map(|e| {
                    CoreValue::Object(vec![
                        ("path".into(), CoreValue::Str(e.path)),
                        ("type_name".into(), CoreValue::Str(e.type_name)),
                        ("member".into(), CoreValue::Str(e.member)),
                        ("member_kind".into(), CoreValue::Str(e.member_kind.into())),
                    ])
                })
                .collect(),
        ),
    )
}

fn build_impact_payload(
    entry: &RegisteredModelEntry,
    mode: &str,
    static_graph: &StaticDependencyGraph,
    trace: Option<&RuntimeDependencyTrace>,
    changed_paths: &[String],
    symbol_ids: &[String],
    transitive: bool,
) -> CoreValue {
    let mut seed_static: Vec<String> = symbol_ids.to_vec();
    let mut seed_runtime: Vec<String> = Vec::new();
    let mut inbound_refs_map: HashMap<String, RuntimeRefEdge> = HashMap::new();
    let inst_by_path: HashMap<&str, &crate::core_model::RuntimeInstanceNode> = trace
        .map(|t| t.instances.iter().map(|i| (i.path.as_str(), i)).collect())
        .unwrap_or_default();

    for raw_p in changed_paths {
        let norm = normalize_candidate_runtime_path(raw_p, entry);
        if mode == "runtime" {
            if let Some(tr) = trace {
                seed_runtime.push(norm.clone());
                if let Some((inst_path, member)) = split_slot_path(&norm) {
                    if let Some(inst) = inst_by_path.get(inst_path.as_str()) {
                        if let Some(tn) = &inst.type_name {
                            seed_static.push(format!("{tn}.{member}"));
                        }
                    }
                    if let Some(inb) = tr.inbound_refs.get(&inst_path) {
                        for r in inb {
                            let k = format!("{}\0{}\0{}", r.from, r.slot_path, r.to);
                            inbound_refs_map.insert(k, r.clone());
                            let ft = inst_by_path
                                .get(r.from.as_str())
                                .and_then(|n| n.type_name.as_deref())
                                .unwrap_or("");
                            seed_runtime.push(format!("edge:{ft}|{}|{inst_path}", r.member));
                        }
                    }
                    for r in &tr.refs {
                        if r.slot_path == norm || r.to == inst_path || r.from == inst_path {
                            let k = format!("{}\0{}\0{}", r.from, r.slot_path, r.to);
                            inbound_refs_map.insert(k, r.clone());
                            if let Some(ft) = inst_by_path
                                .get(r.from.as_str())
                                .and_then(|n| n.type_name.as_deref())
                            {
                                seed_runtime.push(format!("edge:{ft}|{}|{}", r.member, r.to));
                            }
                        }
                    }
                } else if let Some(inst) = inst_by_path.get(norm.as_str()) {
                    if let Some(tn) = &inst.type_name {
                        seed_static.push(format!("type:{tn}"));
                    }
                    if let Some(inb) = tr.inbound_refs.get(&norm) {
                        for r in inb {
                            let k = format!("{}\0{}\0{}", r.from, r.slot_path, r.to);
                            inbound_refs_map.insert(k, r.clone());
                        }
                    }
                }
                continue;
            }
        }
        if let Some((_, member)) = split_slot_path(raw_p) {
            if let Some(matching) = static_graph
                .nodes
                .iter()
                .find(|n| n.id.ends_with(&format!(".{member}")))
            {
                seed_static.push(matching.id.clone());
            }
        } else {
            seed_static.push(raw_p.clone());
        }
    }

    let static_rev = if transitive {
        &static_graph.reverse_transitive
    } else {
        &static_graph.reverse
    };
    let mut affected_symbols_set = BTreeSet::new();
    for s in &seed_static {
        if let Some(deps) = static_rev.get(s) {
            for dep in deps {
                affected_symbols_set.insert(dep.clone());
            }
        }
    }

    struct AffectedConstraint {
        id: String,
        instance: String,
        name: String,
        severity: IrSeverity,
        current_status: String,
    }

    let mut affected_slots_set = BTreeSet::new();
    let mut affected_constraints_map: HashMap<String, AffectedConstraint> = HashMap::new();

    if let Some(tr) = trace {
        let rt_rev = if transitive {
            &tr.reverse_transitive
        } else {
            &tr.reverse
        };
        let mut runtime_reachable = BTreeSet::new();
        for s in &seed_runtime {
            if let Some(deps) = rt_rev.get(s) {
                for dep in deps {
                    runtime_reachable.insert(dep.clone());
                }
            }
        }
        let constraint_by_id: HashMap<&str, &crate::core_model::RuntimeConstraintStatus> =
            tr.constraints.iter().map(|c| (c.id.as_str(), c)).collect();
        for dep in runtime_reachable {
            if let Some(stripped) = dep.strip_prefix("assert:") {
                if let Some(c) = constraint_by_id.get(dep.as_str()) {
                    affected_constraints_map.insert(
                        c.id.clone(),
                        AffectedConstraint {
                            id: c.id.clone(),
                            instance: c.instance.clone(),
                            name: c.name.clone(),
                            severity: c.severity,
                            current_status: c.status.clone(),
                        },
                    );
                } else {
                    affected_constraints_map.insert(
                        dep.clone(),
                        AffectedConstraint {
                            id: dep.clone(),
                            instance: String::new(),
                            name: stripped.to_string(),
                            severity: IrSeverity::Error,
                            current_status: "unknown".to_string(),
                        },
                    );
                }
            } else if !dep.starts_with("edge:")
                && !dep.starts_with("root:")
                && !dep.starts_with("value:")
            {
                affected_slots_set.insert(dep);
            }
        }
    }

    let static_node_by_id: HashMap<&str, &StaticDependencyNode> = static_graph
        .nodes
        .iter()
        .map(|n| (n.id.as_str(), n))
        .collect();
    if mode == "static" {
        for sym in &affected_symbols_set {
            if let Some(node) = static_node_by_id.get(sym.as_str()) {
                if node.kind == StaticDependencyNodeKind::Assert {
                    let name = sym
                        .find('#')
                        .map(|h| sym[h + 1..].to_string())
                        .unwrap_or_else(|| sym.clone());
                    affected_constraints_map.insert(
                        sym.clone(),
                        AffectedConstraint {
                            id: sym.clone(),
                            instance: String::new(),
                            name,
                            severity: node.severity.unwrap_or(IrSeverity::Error),
                            current_status: "unknown".to_string(),
                        },
                    );
                }
            }
        }
    }

    let mut required_checks_set = BTreeSet::new();
    for cid in affected_constraints_map.keys() {
        required_checks_set.insert(cid.clone());
    }
    for sym in seed_static.iter().chain(affected_symbols_set.iter()) {
        if let Some(node) = static_node_by_id.get(sym.as_str()) {
            if matches!(
                node.kind,
                StaticDependencyNodeKind::Assert | StaticDependencyNodeKind::Output
            ) {
                required_checks_set.insert(sym.clone());
            }
        }
    }

    let seed_nodes = if mode == "runtime" {
        let mut all = seed_runtime;
        all.extend(seed_static);
        dedupe_sorted(&all)
    } else {
        dedupe_sorted(&seed_static)
    };
    let affected_symbols: Vec<String> = affected_symbols_set.into_iter().collect();
    let affected_slots: Vec<String> = affected_slots_set.into_iter().collect();
    let mut affected_constraints: Vec<AffectedConstraint> =
        affected_constraints_map.into_values().collect();
    affected_constraints.sort_by(|a, b| a.id.cmp(&b.id));
    let mut inbound_refs: Vec<RuntimeRefEdge> = inbound_refs_map.into_values().collect();
    inbound_refs.sort_by(|a, b| {
        a.from
            .cmp(&b.from)
            .then_with(|| a.slot_path.cmp(&b.slot_path))
            .then_with(|| a.to.cmp(&b.to))
    });
    let required_checks: Vec<String> = required_checks_set.into_iter().collect();

    CoreValue::Object(vec![
        ("ok".into(), CoreValue::Bool(true)),
        ("model_id".into(), CoreValue::Str(entry.id.clone())),
        (
            "contract_sha256".into(),
            CoreValue::Str(entry.contract_sha256.clone()),
        ),
        ("mode".into(), CoreValue::Str(mode.into())),
        (
            "seed_nodes".into(),
            CoreValue::Array(seed_nodes.into_iter().map(CoreValue::Str).collect()),
        ),
        (
            "affected_symbols".into(),
            CoreValue::Array(affected_symbols.into_iter().map(CoreValue::Str).collect()),
        ),
        (
            "affected_slots".into(),
            CoreValue::Array(affected_slots.into_iter().map(CoreValue::Str).collect()),
        ),
        (
            "affected_constraints".into(),
            CoreValue::Array(
                affected_constraints
                    .into_iter()
                    .map(|c| {
                        CoreValue::Object(vec![
                            ("id".into(), CoreValue::Str(c.id)),
                            ("instance".into(), CoreValue::Str(c.instance)),
                            ("name".into(), CoreValue::Str(c.name)),
                            (
                                "severity".into(),
                                CoreValue::Str(c.severity.as_str().into()),
                            ),
                            ("current_status".into(), CoreValue::Str(c.current_status)),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "inbound_references".into(),
            CoreValue::Array(inbound_refs.iter().map(ref_edge_to_core_value).collect()),
        ),
        (
            "required_checks".into(),
            CoreValue::Array(required_checks.into_iter().map(CoreValue::Str).collect()),
        ),
    ])
}

// ---------------- URL component helpers (matching JS encodeURIComponent/decodeURIComponent) ----------------

fn is_uri_component_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
        )
}

fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if is_uri_component_unreserved(b) {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn decode_uri_component(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            let val = u8::from_str_radix(hex, 16).ok()?;
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

// ---------------- transport-neutral JSON-RPC 2.0 McpServerCore ----------------

fn rpc_result(id: CoreValue, result: CoreValue) -> CoreValue {
    CoreValue::Object(vec![
        ("jsonrpc".into(), CoreValue::Str("2.0".into())),
        ("id".into(), id),
        ("result".into(), result),
    ])
}

fn rpc_error(id: CoreValue, code: i64, message: &str) -> CoreValue {
    CoreValue::Object(vec![
        ("jsonrpc".into(), CoreValue::Str("2.0".into())),
        ("id".into(), id),
        (
            "error".into(),
            CoreValue::Object(vec![
                ("code".into(), CoreValue::Int(BigInt::from(code))),
                ("message".into(), CoreValue::Str(message.into())),
            ]),
        ),
    ])
}

/// Transport-neutral JSON-RPC 2.0 Model Context Protocol server dispatching over an [`AgentWorkspace`].
pub struct McpServerCore {
    /// Underlying workspace holding registered contracts and audit records.
    pub workspace: AgentWorkspace,
}

impl McpServerCore {
    /// Wrap an [`AgentWorkspace`] in a JSON-RPC 2.0 protocol dispatcher.
    pub fn new(workspace: AgentWorkspace) -> Self {
        Self { workspace }
    }

    /// Handle one UTF-8 JSON-RPC 2.0 line, returning canonical single-line JSON or `None` for notifications.
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let core_msg = match json_to_core_value(trimmed) {
            Ok(v) => v,
            Err(_) => {
                return Some(
                    core_value_to_json(&rpc_error(CoreValue::Null, -32700, "parse error"))
                        .unwrap_or_default(),
                );
            }
        };
        let res = self.handle_core_message(&core_msg)?;
        Some(core_value_to_json(&res).unwrap_or_default())
    }

    /// Handle one decoded lossless JSON-RPC 2.0 [`CoreValue`] message.
    pub fn handle_core_message(&mut self, msg: &CoreValue) -> Option<CoreValue> {
        if !matches!(msg, CoreValue::Object(_)) {
            return Some(rpc_error(CoreValue::Null, -32600, "invalid request"));
        }
        let id_val = core_obj_get(msg, "id");
        let jsonrpc_val = core_obj_get(msg, "jsonrpc");
        let method_val = core_obj_get(msg, "method");
        let (Some(CoreValue::Str(jver)), Some(CoreValue::Str(method))) = (jsonrpc_val, method_val)
        else {
            return id_val.map(|id| rpc_error(id.clone(), -32600, "invalid request"));
        };
        if jver != "2.0" {
            return id_val.map(|id| rpc_error(id.clone(), -32600, "invalid request"));
        }
        let id_owned = id_val.cloned()?;
        let params_val = core_obj_get(msg, "params");

        match method.as_str() {
            "initialize" => {
                let req_ver = params_val.and_then(|p| core_obj_get(p, "protocolVersion"));
                let negotiated = match req_ver {
                    Some(CoreValue::Str(s)) if s == MCP_LEGACY_PROTOCOL_VERSION => {
                        MCP_LEGACY_PROTOCOL_VERSION
                    }
                    _ => MCP_PROTOCOL_VERSION,
                };
                Some(rpc_result(
                    id_owned,
                    CoreValue::Object(vec![
                        ("protocolVersion".into(), CoreValue::Str(negotiated.into())),
                        (
                            "capabilities".into(),
                            CoreValue::Object(vec![
                                (
                                    "tools".into(),
                                    CoreValue::Object(vec![(
                                        "listChanged".into(),
                                        CoreValue::Bool(false),
                                    )]),
                                ),
                                (
                                    "resources".into(),
                                    CoreValue::Object(vec![
                                        ("subscribe".into(), CoreValue::Bool(false)),
                                        ("listChanged".into(), CoreValue::Bool(false)),
                                    ]),
                                ),
                            ]),
                        ),
                        (
                            "serverInfo".into(),
                            CoreValue::Object(vec![
                                ("name".into(), CoreValue::Str("decl-mcp".into())),
                                (
                                    "version".into(),
                                    CoreValue::Str(env!("CARGO_PKG_VERSION").into()),
                                ),
                            ]),
                        ),
                    ]),
                ))
            }
            "ping" => Some(rpc_result(id_owned, CoreValue::Object(Vec::new()))),
            "tools/list" => Some(rpc_result(
                id_owned,
                CoreValue::Object(vec![(
                    "tools".into(),
                    self.workspace.to_tool_definitions(ToolSchemaFormat::Mcp),
                )]),
            )),
            "tools/call" => {
                let Some(p @ CoreValue::Object(_)) = params_val else {
                    return Some(rpc_error(
                        id_owned,
                        -32602,
                        "tools/call requires params object",
                    ));
                };
                let Some(CoreValue::Str(name)) = core_obj_get(p, "name") else {
                    return Some(rpc_error(
                        id_owned,
                        -32602,
                        "tools/call requires string params.name",
                    ));
                };
                if name.is_empty() {
                    return Some(rpc_error(
                        id_owned,
                        -32602,
                        "tools/call requires string params.name",
                    ));
                }
                let default_args = CoreValue::Object(Vec::new());
                let args_val = core_obj_get(p, "arguments").unwrap_or(&default_args);
                if !matches!(args_val, CoreValue::Object(_)) {
                    return Some(rpc_error(
                        id_owned,
                        -32602,
                        "tools/call params.arguments must be an object",
                    ));
                }
                let res = self.workspace.call_tool_core(name, args_val);
                Some(rpc_result(
                    id_owned,
                    CoreValue::Object(vec![
                        (
                            "content".into(),
                            CoreValue::Array(vec![CoreValue::Object(vec![
                                ("type".into(), CoreValue::Str("text".into())),
                                ("text".into(), CoreValue::Str(res.content_json)),
                            ])]),
                        ),
                        ("structuredContent".into(), res.content_core),
                        ("isError".into(), CoreValue::Bool(res.is_error)),
                    ]),
                ))
            }
            "resources/list" => {
                let mut list = Vec::new();
                for id in self.workspace.registered_model_ids() {
                    let enc_id = encode_uri_component(&id);
                    list.push(CoreValue::Object(vec![
                        (
                            "uri".into(),
                            CoreValue::Str(format!("decl://models/{enc_id}/summary")),
                        ),
                        ("name".into(), CoreValue::Str(format!("{id} summary"))),
                        ("mimeType".into(), CoreValue::Str("application/json".into())),
                    ]));
                    list.push(CoreValue::Object(vec![
                        (
                            "uri".into(),
                            CoreValue::Str(format!("decl://models/{enc_id}/ir")),
                        ),
                        ("name".into(), CoreValue::Str(format!("{id} decl-ir/v1"))),
                        ("mimeType".into(), CoreValue::Str("application/json".into())),
                    ]));
                    list.push(CoreValue::Object(vec![
                        (
                            "uri".into(),
                            CoreValue::Str(format!("decl://models/{enc_id}/schema")),
                        ),
                        ("name".into(), CoreValue::Str(format!("{id} JSON Schema"))),
                        (
                            "mimeType".into(),
                            CoreValue::Str("application/schema+json".into()),
                        ),
                    ]));
                }
                for id in self.workspace.registered_transition_ids() {
                    let enc_id = encode_uri_component(&id);
                    list.push(CoreValue::Object(vec![
                        (
                            "uri".into(),
                            CoreValue::Str(format!("decl://transitions/{enc_id}/summary")),
                        ),
                        (
                            "name".into(),
                            CoreValue::Str(format!("{id} transition summary")),
                        ),
                        ("mimeType".into(), CoreValue::Str("application/json".into())),
                    ]));
                    list.push(CoreValue::Object(vec![
                        (
                            "uri".into(),
                            CoreValue::Str(format!("decl://transitions/{enc_id}/ir")),
                        ),
                        (
                            "name".into(),
                            CoreValue::Str(format!("{id} decl-transition/v1")),
                        ),
                        ("mimeType".into(), CoreValue::Str("application/json".into())),
                    ]));
                }
                list.push(CoreValue::Object(vec![
                    ("uri".into(), CoreValue::Str("decl://audit/log".into())),
                    ("name".into(), CoreValue::Str("Audit chain log".into())),
                    ("mimeType".into(), CoreValue::Str("application/json".into())),
                ]));
                Some(rpc_result(
                    id_owned,
                    CoreValue::Object(vec![("resources".into(), CoreValue::Array(list))]),
                ))
            }
            "resources/read" => {
                let Some(p @ CoreValue::Object(_)) = params_val else {
                    return Some(rpc_error(
                        id_owned,
                        -32602,
                        "resources/read requires params object",
                    ));
                };
                let Some(CoreValue::Str(uri)) = core_obj_get(p, "uri") else {
                    return Some(rpc_error(
                        id_owned,
                        -32602,
                        "resources/read requires string params.uri",
                    ));
                };
                if uri.is_empty() {
                    return Some(rpc_error(
                        id_owned,
                        -32602,
                        "resources/read requires string params.uri",
                    ));
                }
                let Some((mime_type, text)) = self.workspace.read_resource(uri) else {
                    return Some(rpc_error(
                        id_owned,
                        -32602,
                        &format!("resource not found: {uri}"),
                    ));
                };
                Some(rpc_result(
                    id_owned,
                    CoreValue::Object(vec![(
                        "contents".into(),
                        CoreValue::Array(vec![CoreValue::Object(vec![
                            ("uri".into(), CoreValue::Str(uri.clone())),
                            ("mimeType".into(), CoreValue::Str(mime_type)),
                            ("text".into(), CoreValue::Str(text)),
                        ])]),
                    )]),
                ))
            }
            _ => Some(rpc_error(
                id_owned,
                -32601,
                &format!("method not found: {method}"),
            )),
        }
    }
}

/// Connect an [`AgentWorkspace`] over any newline-delimited JSON-RPC transport closure.
pub fn connect_mcp_server<F>(workspace: AgentWorkspace, mut send: F) -> impl FnMut(&str)
where
    F: FnMut(&str),
{
    let mut server = McpServerCore::new(workspace);
    move |line: &str| {
        if let Some(out) = server.handle_line(line) {
            send(&out);
        }
    }
}
