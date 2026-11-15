//! Portable Semantic IR (`decl-ir/v1`): syntax-free, file-free declaration and
//! module-graph interchange format for Decl (`docs/design/06_stage1_semantic_core.md`).

use crate::ast::*;
use crate::checker::check_surface;
use crate::module::load_modules;
use crate::package::{open_package_universe, verify_lock};
use crate::parse::parse_source;
use crate::semantics::{js_num_str, json_str, read_json, sort_diags, Diag, Fail, Num, Value};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::LazyLock;

/// Current portable IR wire version.
pub const IR_VERSION: &str = "1.0";

/// 1-based provenance metadata carried by IR nodes when lowered from source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrOrigin {
    /// Logical module identifier or source path.
    pub source: String,
    /// 1-based starting line.
    pub line: Option<usize>,
    /// 1-based starting column.
    pub col: Option<usize>,
    /// 1-based ending line.
    pub end_line: Option<usize>,
    /// 1-based ending column.
    pub end_col: Option<usize>,
}

/// Lossless tagged scalar literal in `decl-ir/v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrScalar {
    /// Integer literal in canonical decimal form.
    Int(String),
    /// Finite floating-point literal in canonical decimal/scientific form.
    Float(String),
    /// Boolean literal.
    Bool(bool),
    /// String literal.
    Str(String),
    /// Null literal.
    Null,
}

/// Lossless range or array bound in `decl-ir/v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrBound {
    /// Integer bound in canonical decimal form.
    Int(String),
    /// Float bound in canonical decimal/scientific form.
    Float(String),
    /// Named constant bound.
    Const(String),
}

/// Diagnostic severity level in `decl-ir/v1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrSeverity {
    /// Fatal validation/check error.
    Error,
    /// Non-fatal warning.
    Warn,
    /// Informational diagnostic.
    Info,
}

impl IrSeverity {
    /// Canonical string spelling (`"error"`, `"warn"`, or `"info"`).
    pub fn as_str(&self) -> &'static str {
        match self {
            IrSeverity::Error => "error",
            IrSeverity::Warn => "warn",
            IrSeverity::Info => "info",
        }
    }

    /// Parse a canonical severity string.
    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "error" => Some(IrSeverity::Error),
            "warn" => Some(IrSeverity::Warn),
            "info" => Some(IrSeverity::Info),
            _ => None,
        }
    }
}

/// Template string part in `decl-ir/v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrTemplatePart {
    /// Literal text fragment.
    Text(String),
    /// Interpolated expression fragment.
    Expr(IrExpr),
}

/// Constraint or type failure `else` tail in `decl-ir/v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrElseTail {
    /// Inline diagnostic tail with severity and template parts.
    Inline {
        /// Diagnostic severity.
        severity: IrSeverity,
        /// Rendered message template.
        template: Vec<IrTemplatePart>,
    },
    /// Reference to a declared `diagnostic` template.
    Ref {
        /// Referenced diagnostic template name.
        name: String,
        /// Template arguments.
        args: Vec<IrExpr>,
    },
}

/// Metadata annotation attached to a declaration or member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrAnnotation {
    /// Annotation name.
    pub name: String,
    /// Annotation argument expressions.
    pub args: Vec<IrExpr>,
    /// Optional 1-based source provenance.
    pub origin: Option<IrOrigin>,
}

/// Portable type representation in `decl-ir/v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrType {
    /// Primitive built-in type (`int`, `uint`, `float`, `bool`, `string`, `null`).
    Prim(String),
    /// Literal singleton type.
    Lit(IrScalar),
    /// Inclusive or half-open numeric range type.
    Range {
        /// Lower bound.
        lo: IrBound,
        /// Upper bound.
        hi: IrBound,
        /// Whether the upper bound is excluded (`..<`).
        excl: bool,
    },
    /// Regex pattern string type.
    Pattern(String),
    /// Closed or open record type.
    Record {
        /// Declared members in source order.
        members: Vec<IrMember>,
        /// Whether unspecified fields are permitted (`...`).
        open: bool,
    },
    /// Homogeneous key-value map type.
    Map {
        /// Key type.
        key: Box<IrType>,
        /// Value type.
        val: Box<IrType>,
    },
    /// Array type with optional cardinality bounds.
    Array {
        /// Element type.
        elem: Box<IrType>,
        /// Optional lower length bound.
        lo: Option<IrBound>,
        /// Optional upper length bound.
        hi: Option<IrBound>,
        /// Whether upper bound is exclusive.
        excl: bool,
    },
    /// Tagged or untagged union type (`A | B`).
    Union(Vec<IrType>),
    /// Intersection type (`A & B`).
    Isect(Vec<IrType>),
    /// Function type `(T1, T2) -> R`.
    Func {
        /// Parameter types.
        params: Vec<IrType>,
        /// Return type.
        ret: Box<IrType>,
    },
    /// Named type application, refinement predicates, or record extension.
    Named {
        /// Qualified type name.
        name: String,
        /// Generic type arguments.
        args: Vec<IrType>,
        /// Refinement predicates (`where (...)`).
        preds: Vec<IrExpr>,
        /// Extended record base or extension body.
        ext: Option<Box<IrType>>,
    },
}

/// Explicit record member variant in `decl-ir/v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrMemberBody {
    /// Required input/output value member (`x: T`).
    Required {
        /// Member name.
        name: String,
        /// Declared type.
        ty: IrType,
    },
    /// Optional value member (`x?: T`).
    Optional {
        /// Member name.
        name: String,
        /// Declared type.
        ty: IrType,
    },
    /// Defaulted value member (`x?: T = e`).
    Defaulted {
        /// Member name.
        name: String,
        /// Declared type.
        ty: IrType,
        /// Default expression.
        expr: IrExpr,
    },
    /// Derived computed member (`x [: T] = e`).
    Derived {
        /// Member name.
        name: String,
        /// Optional type annotation.
        ty: Option<IrType>,
        /// Defining expression.
        expr: IrExpr,
    },
    /// Hidden helper member (`x$ [: T] = e`).
    Hidden {
        /// Member name.
        name: String,
        /// Optional type annotation.
        ty: Option<IrType>,
        /// Defining expression.
        expr: IrExpr,
    },
    /// Lexical context declaration (`$parent: ref<P>`).
    Context {
        /// Context variable (`$parent`, `$root`, or `$key`).
        variable: String,
        /// Declared context type.
        ty: IrType,
    },
    /// Validation constraint (`assert name: cond [else tail]`).
    Assert {
        /// Constraint identifier.
        name: String,
        /// Boolean condition expression.
        cond: IrExpr,
        /// Optional `else` tail.
        tail: Option<IrElseTail>,
    },
    /// Conditional member group (`when cond { ... }`).
    When {
        /// Guard condition.
        cond: IrExpr,
        /// Guarded members.
        body: Vec<IrMember>,
    },
}

/// Explicit record member representation in `decl-ir/v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrMember {
    /// Member variant payload.
    pub body: IrMemberBody,
    /// Attached metadata annotations.
    pub annotations: Vec<IrAnnotation>,
    /// Optional provenance metadata.
    pub origin: Option<IrOrigin>,
}

/// Comprehension generator clause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrForClause {
    /// Bound loop variable.
    pub v: String,
    /// Iterable expression.
    pub iter: IrExpr,
    /// Filter predicates.
    pub filters: Vec<IrExpr>,
}

/// Object literal entry in `decl-ir/v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrObjEntry {
    /// Explicit key-value entry.
    Kv {
        /// Entry key.
        key: String,
        /// Entry expression.
        val: IrExpr,
    },
    /// Record spread entry (`...expr`).
    Spread(IrExpr),
}

/// Array literal item in `decl-ir/v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrArrItem {
    /// Whether this item spreads its expression (`...xs`).
    pub spread: bool,
    /// Item expression.
    pub expr: IrExpr,
}

/// Match expression arm in `decl-ir/v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrMatchArm {
    /// Bound arm variable.
    pub v: String,
    /// Optional matched type; omitted on wildcard arm.
    pub ty: Option<IrType>,
    /// Arm result expression.
    pub body: IrExpr,
}

/// Syntax-free expression representation in `decl-ir/v1` (no `paren` node).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrExpr {
    /// Tagged scalar literal.
    Lit(IrScalar),
    /// Quantity literal (`num` + `unit`).
    Quantity {
        /// Canonical numeric representation.
        num: String,
        /// Unit identifier.
        unit: String,
    },
    /// Interpolated template string.
    Template(Vec<IrTemplatePart>),
    /// Lexical or qualified identifier.
    Name(String),
    /// Context variable (`$this`, `$parent`, `$root`, `$key`, `$path`).
    Ctx(String),
    /// Inverse reference query (`$referrers(Type, "member")`).
    Referrers {
        /// Source record type name.
        ty: String,
        /// Referring field name.
        member: String,
    },
    /// Object literal.
    Obj(Vec<IrObjEntry>),
    /// Array literal.
    Arr(Vec<IrArrItem>),
    /// Array comprehension.
    Comp {
        /// Element expression.
        head: Box<IrExpr>,
        /// Generator clauses.
        clauses: Vec<IrForClause>,
    },
    /// Map comprehension.
    MapComp {
        /// Key expression.
        key: Box<IrExpr>,
        /// Value expression.
        val: Box<IrExpr>,
        /// Generator clauses.
        clauses: Vec<IrForClause>,
    },
    /// Binary operator application.
    Bin {
        /// Operator token.
        op: String,
        /// Left operand.
        l: Box<IrExpr>,
        /// Right operand.
        r: Box<IrExpr>,
    },
    /// Unary operator application.
    Un {
        /// Operator token.
        op: String,
        /// Operand.
        x: Box<IrExpr>,
    },
    /// Conditional expression (`if c then t else f`).
    If {
        /// Condition expression.
        c: Box<IrExpr>,
        /// Then branch.
        t: Box<IrExpr>,
        /// Else branch.
        f: Box<IrExpr>,
    },
    /// Anonymous function (`(p1, p2) => body`).
    Lambda {
        /// Parameter names.
        params: Vec<String>,
        /// Body expression.
        body: Box<IrExpr>,
    },
    /// Function call (`fn(args...)`).
    Call {
        /// Callee expression.
        fun: Box<IrExpr>,
        /// Positional argument expressions.
        args: Vec<IrExpr>,
    },
    /// Field or safe-navigation member access (`x.name`, `x?.name`).
    Member {
        /// Receiver expression.
        x: Box<IrExpr>,
        /// Field name.
        name: String,
        /// Whether safe navigation (`?.`) is used.
        safe: bool,
    },
    /// Index access (`x[i]`).
    Index {
        /// Indexed expression.
        x: Box<IrExpr>,
        /// Index expression.
        i: Box<IrExpr>,
    },
    /// Record patch expression (`base with patch`).
    With {
        /// Base record expression.
        base: Box<IrExpr>,
        /// Patch expression.
        patch: Box<IrExpr>,
    },
    /// Regex pattern literal (`/re/`).
    Pattern(String),
    /// Type match expression (`match subject { ... }`).
    Match {
        /// Matched value expression.
        subject: Box<IrExpr>,
        /// Match arms in order.
        arms: Vec<IrMatchArm>,
    },
}

/// Type parameter in `decl-ir/v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrTypeParam {
    /// Parameter name.
    pub name: String,
    /// Optional constraint type.
    pub ty: Option<IrType>,
}

/// Typed parameter for functions and diagnostics in `decl-ir/v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrTypedParam {
    /// Parameter name.
    pub name: String,
    /// Parameter type.
    pub ty: IrType,
}

/// Dimension product term (`name^exp`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrDimTerm {
    /// Base or derived dimension name.
    pub name: String,
    /// Integer exponent.
    pub exp: i32,
}

/// Import or re-export item in `decl-ir/v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrImportItem {
    /// Exported symbol name.
    pub name: String,
    /// Optional local alias.
    pub alias: Option<String>,
}

/// Declaration payload variants in `decl-ir/v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrDeclBody {
    /// Type declaration (`type Name[params] = T [else tail]`).
    Type {
        /// Declared type name.
        name: String,
        /// Optional generic parameters.
        params: Vec<IrTypeParam>,
        /// Type definition.
        ty: IrType,
        /// Optional default `else` tail.
        tail: Option<IrElseTail>,
    },
    /// Constant declaration (`const name [: T] = expr`).
    Const {
        /// Constant name.
        name: String,
        /// Optional type annotation.
        ty: Option<IrType>,
        /// Value expression.
        expr: IrExpr,
    },
    /// Pure helper function (`func name(params) [: ret] = body`).
    Func {
        /// Function name.
        name: String,
        /// Typed parameters.
        params: Vec<IrTypedParam>,
        /// Optional return type annotation.
        ret: Option<IrType>,
        /// Body expression.
        body: IrExpr,
    },
    /// Exportable output root (`output name: T = expr`).
    Output {
        /// Root name.
        name: String,
        /// Declared type.
        ty: IrType,
        /// Root expression.
        expr: IrExpr,
    },
    /// Document input root (`input name: T [= fallback]`).
    Input {
        /// Root name.
        name: String,
        /// Declared type.
        ty: IrType,
        /// Optional fallback expression.
        fallback: Option<IrExpr>,
    },
    /// Diagnostic template declaration (`diagnostic Name(params): severity template`).
    Diagnostic {
        /// Template name.
        name: String,
        /// Parameters.
        params: Vec<IrTypedParam>,
        /// Severity.
        severity: IrSeverity,
        /// Template parts.
        template: Vec<IrTemplatePart>,
    },
    /// Base or derived physical dimension (`dimension L` / `dimension V = L / T`).
    Dimension {
        /// Dimension name.
        name: String,
        /// Optional derived product terms (`None` for base dimension).
        terms: Option<Vec<IrDimTerm>>,
    },
    /// Physical unit declaration (`unit m: L` / `unit km = 1000 * m`).
    Unit {
        /// Unit name.
        name: String,
        /// Optional dimension name (for base unit).
        dim: Option<String>,
        /// Optional conversion factor expression.
        factor: Option<IrExpr>,
        /// Optional reference base unit.
        base: Option<String>,
    },
    /// Module import declaration.
    Import {
        /// Source module identifier or specifier.
        from: String,
        /// Named imported items (`None` for namespace import).
        names: Option<Vec<IrImportItem>>,
        /// Namespace binding (`Some` for `import * as ns`).
        ns: Option<String>,
    },
    /// Module re-export declaration.
    ReExport {
        /// Source module identifier or specifier.
        from: String,
        /// Re-exported items.
        names: Vec<IrImportItem>,
    },
}

/// Portable declaration representation in `decl-ir/v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrDecl {
    /// Declaration payload.
    pub body: IrDeclBody,
    /// Whether the declaration is exported.
    pub exported: bool,
    /// Attached metadata annotations.
    pub annotations: Vec<IrAnnotation>,
    /// Optional 1-based provenance metadata.
    pub origin: Option<IrOrigin>,
}

/// Self-contained module in an `IrEnvelope`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrModule {
    /// Unique module identifier within the envelope.
    pub id: String,
    /// Module declarations in source order.
    pub declarations: Vec<IrDecl>,
    /// Optional module-level provenance metadata.
    pub origin: Option<IrOrigin>,
}

/// Top-level `decl-ir/v1` envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrEnvelope {
    /// Wire version tag (`"1.0"`).
    pub ir_version: String,
    /// Entry module identifier.
    pub entry: String,
    /// Self-contained modules in the universe.
    pub modules: Vec<IrModule>,
    /// Explicit extension capability identifiers (`[]` when portable).
    pub extensions: Vec<String>,
}

/// 1-based compile-time diagnostic source coordinate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrLocation {
    /// Reported file or module identifier.
    pub file: String,
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number.
    pub col: usize,
}

/// Report entry matching §12.2 field order (`file, code, id, severity, message, path, location`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreDiagnostic {
    /// Reported file or module identifier.
    pub file: String,
    /// Optional diagnostic code (e.g. `E1001`).
    pub code: Option<String>,
    /// Optional constraint identifier (`Type.assert`).
    pub id: Option<String>,
    /// Severity level (`error`, `warn`, or `info`).
    pub severity: IrSeverity,
    /// Rendered diagnostic message.
    pub message: String,
    /// Canonical value path (empty for module-level diagnostics).
    pub path: String,
    /// 1-based source location when available.
    pub location: Option<IrLocation>,
}

impl CoreDiagnostic {
    /// Serialize this diagnostic to compact single-line JSON in exact §12.2 field order.
    pub fn to_json(&self) -> String {
        let mut parts = vec![format!("\"file\":{}", json_str(&self.file))];
        if let Some(c) = &self.code {
            parts.push(format!("\"code\":{}", json_str(c)));
        }
        if let Some(id) = &self.id {
            parts.push(format!("\"id\":{}", json_str(id)));
        }
        parts.push(format!("\"severity\":{}", json_str(self.severity.as_str())));
        parts.push(format!("\"message\":{}", json_str(&self.message)));
        parts.push(format!("\"path\":{}", json_str(&self.path)));
        if let Some(loc) = &self.location {
            parts.push(format!(
                "\"location\":{{\"file\":{},\"line\":{},\"col\":{}}}",
                json_str(&loc.file),
                loc.line,
                loc.col
            ));
        }
        format!("{{{}}}", parts.join(","))
    }
}

/// Result of parsing or lowering into `decl-ir/v1`.
#[derive(Debug, Clone)]
pub struct IrParseResult {
    /// Whether parsing and validation succeeded with no errors.
    pub ok: bool,
    /// Validated IR envelope when `ok` is `true`.
    pub envelope: Option<IrEnvelope>,
    /// Ordered diagnostics produced during parsing/lowering.
    pub diagnostics: Vec<CoreDiagnostic>,
}

static INT_LEX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^-?(?:0|[1-9][0-9]*)$").unwrap());
static FLOAT_LEX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^-?(?:0|[1-9][0-9]*)(?:\.[0-9]+(?:[eE][+-]?[0-9]+)?|[eE][+-]?[0-9]+)$").unwrap()
});
static NUM_LEX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?$").unwrap()
});

fn is_prim_name(s: &str) -> bool {
    matches!(s, "int" | "uint" | "float" | "bool" | "string" | "null")
}
fn is_ctx_name(s: &str) -> bool {
    matches!(s, "$this" | "$parent" | "$root" | "$key" | "$path")
}
fn is_decl_ctx_var(s: &str) -> bool {
    matches!(s, "$parent" | "$root" | "$key")
}

/// Format a finite `f64` using Decl's canonical float lexeme rule (always contains `.` or `e`/`E`).
pub fn canonical_float(n: f64) -> Result<String, String> {
    if !n.is_finite() {
        return Err("non-finite float".into());
    }
    let norm = if n == 0.0 { 0.0 } else { n };
    let s = js_num_str(norm);
    if s.contains('.') || s.contains('e') || s.contains('E') {
        Ok(s)
    } else {
        Ok(format!("{s}.0"))
    }
}

/// Construct a [`CoreDiagnostic`] matching §12.2 structure.
pub fn make_core_diagnostic(
    file: impl Into<String>,
    severity: IrSeverity,
    message: impl Into<String>,
    path: impl Into<String>,
    code: Option<&str>,
    id: Option<&str>,
    location: Option<IrLocation>,
) -> CoreDiagnostic {
    CoreDiagnostic {
        file: file.into(),
        code: code.map(str::to_string),
        id: id.map(str::to_string),
        severity,
        message: message.into(),
        path: path.into(),
        location,
    }
}

/// Convert an internal [`Diag`] into a [`CoreDiagnostic`] tagged with `file`.
pub fn diag_to_core_diagnostic(file: &str, d: &Diag) -> CoreDiagnostic {
    let sev = IrSeverity::parse_str(&d.severity).unwrap_or(IrSeverity::Error);
    let loc = d.loc.map(|l| IrLocation {
        file: file.to_string(),
        line: l.sl + 1,
        col: l.sc + 1,
    });
    CoreDiagnostic {
        file: file.to_string(),
        code: d.code.clone(),
        id: d.id.clone(),
        severity: sev,
        message: d.message.clone(),
        path: d.path.clone(),
        location: loc,
    }
}

/// Strict RFC-8259 JSON syntax validator run before calling [`read_json`] to prevent out-of-bounds panics on malformed JSON.
pub(crate) fn validate_json_rfc8259(src: &str) -> Result<(), String> {
    struct Parser<'a> {
        b: &'a [u8],
        i: usize,
    }
    impl<'a> Parser<'a> {
        fn ws(&mut self) {
            while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n') {
                self.i += 1;
            }
        }
        fn parse_string(&mut self) -> Result<(), String> {
            if self.b.get(self.i) != Some(&b'"') {
                return Err(format!("expected '\"' at byte {}", self.i));
            }
            self.i += 1;
            while self.i < self.b.len() {
                match self.b[self.i] {
                    b'"' => {
                        self.i += 1;
                        return Ok(());
                    }
                    b'\\' => {
                        self.i += 1;
                        let Some(&esc) = self.b.get(self.i) else {
                            return Err("unterminated escape in JSON string".into());
                        };
                        match esc {
                            b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => self.i += 1,
                            b'u' => {
                                self.i += 1;
                                for _ in 0..4 {
                                    let Some(&h) = self.b.get(self.i) else {
                                        return Err("incomplete \\u escape in JSON string".into());
                                    };
                                    if !h.is_ascii_hexdigit() {
                                        return Err("invalid hex digit in \\u escape".into());
                                    }
                                    self.i += 1;
                                }
                            }
                            _ => return Err(format!("invalid JSON escape '\\{}'", esc as char)),
                        }
                    }
                    c if c < 0x20 => {
                        return Err(format!("unescaped control byte 0x{c:02x} in JSON string"));
                    }
                    _ => {
                        self.i += 1;
                    }
                }
            }
            Err("unterminated JSON string".into())
        }
        fn parse_number(&mut self) -> Result<(), String> {
            let start = self.i;
            if self.b.get(self.i) == Some(&b'-') {
                self.i += 1;
            }
            match self.b.get(self.i) {
                Some(&b'0') => self.i += 1,
                Some(b'1'..=b'9') => {
                    self.i += 1;
                    while matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
                        self.i += 1;
                    }
                }
                _ => return Err(format!("invalid JSON number at byte {start}")),
            }
            if self.b.get(self.i) == Some(&b'.') {
                self.i += 1;
                if !matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
                    return Err(format!("expected digit after '.' at byte {}", self.i));
                }
                while matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
                    self.i += 1;
                }
            }
            if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
                self.i += 1;
                if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                    self.i += 1;
                }
                if !matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
                    return Err(format!("expected exponent digit at byte {}", self.i));
                }
                while matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
                    self.i += 1;
                }
            }
            Ok(())
        }
        fn parse_value(&mut self) -> Result<(), String> {
            self.ws();
            let Some(&ch) = self.b.get(self.i) else {
                return Err("unexpected end of JSON input".into());
            };
            match ch {
                b'{' => {
                    self.i += 1;
                    self.ws();
                    if self.b.get(self.i) == Some(&b'}') {
                        self.i += 1;
                        return Ok(());
                    }
                    loop {
                        self.ws();
                        self.parse_string()?;
                        self.ws();
                        if self.b.get(self.i) != Some(&b':') {
                            return Err(format!("expected ':' at byte {}", self.i));
                        }
                        self.i += 1;
                        self.parse_value()?;
                        self.ws();
                        match self.b.get(self.i) {
                            Some(&b',') => self.i += 1,
                            Some(&b'}') => {
                                self.i += 1;
                                return Ok(());
                            }
                            _ => return Err(format!("expected ',' or '}}' at byte {}", self.i)),
                        }
                    }
                }
                b'[' => {
                    self.i += 1;
                    self.ws();
                    if self.b.get(self.i) == Some(&b']') {
                        self.i += 1;
                        return Ok(());
                    }
                    loop {
                        self.parse_value()?;
                        self.ws();
                        match self.b.get(self.i) {
                            Some(&b',') => self.i += 1,
                            Some(&b']') => {
                                self.i += 1;
                                return Ok(());
                            }
                            _ => return Err(format!("expected ',' or ']' at byte {}", self.i)),
                        }
                    }
                }
                b'"' => self.parse_string(),
                b't' => {
                    if self.b[self.i..].starts_with(b"true") {
                        self.i += 4;
                        Ok(())
                    } else {
                        Err(format!("unexpected token at byte {}", self.i))
                    }
                }
                b'f' => {
                    if self.b[self.i..].starts_with(b"false") {
                        self.i += 5;
                        Ok(())
                    } else {
                        Err(format!("unexpected token at byte {}", self.i))
                    }
                }
                b'n' => {
                    if self.b[self.i..].starts_with(b"null") {
                        self.i += 4;
                        Ok(())
                    } else {
                        Err(format!("unexpected token at byte {}", self.i))
                    }
                }
                b'-' | b'0'..=b'9' => self.parse_number(),
                _ => Err(format!(
                    "unexpected character '{}' at byte {}",
                    ch as char, self.i
                )),
            }
        }
    }
    let mut p = Parser {
        b: src.as_bytes(),
        i: 0,
    };
    p.parse_value()?;
    p.ws();
    if p.i < p.b.len() {
        return Err(format!("trailing JSON characters at byte {}", p.i));
    }
    Ok(())
}

// ---------------- AST <-> IR lowering ----------------

fn loc_to_origin(loc: Option<Loc>, source: Option<&str>) -> Option<IrOrigin> {
    let source = source?;
    match loc {
        None => Some(IrOrigin {
            source: source.to_string(),
            line: None,
            col: None,
            end_line: None,
            end_col: None,
        }),
        Some(l) => Some(IrOrigin {
            source: source.to_string(),
            line: Some(l.sl + 1),
            col: Some(l.sc + 1),
            end_line: Some(l.el + 1),
            end_col: Some(l.ec + 1),
        }),
    }
}

fn origin_to_loc(origin: Option<&IrOrigin>) -> Option<Loc> {
    let o = origin?;
    let line = o.line?;
    let col = o.col?;
    Some(Loc {
        sl: line.saturating_sub(1),
        sc: col.saturating_sub(1),
        el: o.end_line.unwrap_or(line).saturating_sub(1),
        ec: o.end_col.unwrap_or(col).saturating_sub(1),
    })
}

fn scalar_from_value(v: &Value) -> IrScalar {
    match v {
        Value::Null => IrScalar::Null,
        Value::Bool(b) => IrScalar::Bool(*b),
        Value::Int(n) => IrScalar::Int(n.to_string()),
        Value::Float(f) => IrScalar::Float(canonical_float(*f).expect("finite float literal")),
        Value::Str(s) => IrScalar::Str(s.to_string()),
        other => panic!("unexpected AST literal scalar: {other:?}"),
    }
}

fn scalar_to_value(s: &IrScalar) -> Value {
    match s {
        IrScalar::Null => Value::Null,
        IrScalar::Bool(b) => Value::Bool(*b),
        IrScalar::Int(v) => Value::Int(Num::parse_str(v).expect("validated int scalar")),
        IrScalar::Float(v) => Value::Float(v.parse::<f64>().expect("validated float scalar")),
        IrScalar::Str(v) => Value::Str(v.clone().into()),
    }
}

fn bound_from_value(v: &Value, from_array: bool) -> IrBound {
    match v {
        Value::Str(s) => IrBound::Const(s.to_string()),
        Value::Int(n) => IrBound::Int(n.to_string()),
        Value::Float(f) => {
            if from_array && f.is_finite() && f.fract() == 0.0 && f.abs() < 9007199254740992.0 {
                IrBound::Int(format!("{}", *f as i64))
            } else {
                IrBound::Float(canonical_float(*f).expect("finite float bound"))
            }
        }
        other => panic!("unexpected AST bound: {other:?}"),
    }
}

fn bound_to_value(b: &IrBound) -> Value {
    match b {
        IrBound::Const(n) => Value::Str(n.clone().into()),
        IrBound::Int(v) => Value::Int(Num::parse_str(v).expect("validated int bound")),
        IrBound::Float(v) => Value::Float(v.parse::<f64>().expect("validated float bound")),
    }
}

fn ast_to_ir_template(parts: &[TPart]) -> Vec<IrTemplatePart> {
    parts
        .iter()
        .map(|p| match p {
            TPart::Text(t) => IrTemplatePart::Text(t.clone()),
            TPart::Expr(ex) => IrTemplatePart::Expr(ast_to_ir_expr(ex)),
        })
        .collect()
}

fn ir_to_ast_template(parts: &[IrTemplatePart]) -> Vec<TPart> {
    parts
        .iter()
        .map(|p| match p {
            IrTemplatePart::Text(t) => TPart::Text(t.clone()),
            IrTemplatePart::Expr(ex) => TPart::Expr(Rc::new(ir_to_ast_expr(ex))),
        })
        .collect()
}

fn ast_to_ir_tail(tail: &Tail) -> IrElseTail {
    match tail {
        Tail::Inline { severity, template } => IrElseTail::Inline {
            severity: IrSeverity::parse_str(severity).unwrap_or(IrSeverity::Error),
            template: ast_to_ir_template(template),
        },
        Tail::Ref { name, args } => IrElseTail::Ref {
            name: name.clone(),
            args: args.iter().map(|a| ast_to_ir_expr(a)).collect(),
        },
    }
}

fn ir_to_ast_tail(tail: &IrElseTail) -> Tail {
    match tail {
        IrElseTail::Inline { severity, template } => Tail::Inline {
            severity: severity.as_str().to_string(),
            template: ir_to_ast_template(template),
        },
        IrElseTail::Ref { name, args } => Tail::Ref {
            name: name.clone(),
            args: args.iter().map(|a| Rc::new(ir_to_ast_expr(a))).collect(),
        },
    }
}

fn ast_to_ir_ann(a: &Annotation, source: Option<&str>) -> IrAnnotation {
    IrAnnotation {
        name: a.name.clone(),
        args: a.args.iter().map(|x| ast_to_ir_expr(x)).collect(),
        origin: loc_to_origin(a.loc, source),
    }
}

fn ir_to_ast_ann(a: &IrAnnotation) -> Annotation {
    Annotation {
        name: a.name.clone(),
        args: a.args.iter().map(|x| Rc::new(ir_to_ast_expr(x))).collect(),
        loc: origin_to_loc(a.origin.as_ref()),
    }
}

fn ast_to_ir_expr(expr: &Expr) -> IrExpr {
    match expr {
        Expr::Paren(x) => ast_to_ir_expr(x),
        Expr::Lit(v) => IrExpr::Lit(scalar_from_value(v)),
        Expr::UnitLit { num, unit } => IrExpr::Quantity {
            num: canonical_float(*num).expect("finite quantity literal"),
            unit: unit.clone(),
        },
        Expr::Template(parts) => IrExpr::Template(ast_to_ir_template(parts)),
        Expr::Name(name) => IrExpr::Name(name.clone()),
        Expr::Ctx(name) => IrExpr::Ctx(name.clone()),
        Expr::Referrers { ty, member } => IrExpr::Referrers {
            ty: ty.clone(),
            member: member.clone(),
        },
        Expr::Obj(entries) => IrExpr::Obj(
            entries
                .iter()
                .map(|(k, v)| {
                    if k == "..." {
                        if let Expr::Spread(inner) = &**v {
                            return IrObjEntry::Spread(ast_to_ir_expr(inner));
                        }
                    }
                    IrObjEntry::Kv {
                        key: k.clone(),
                        val: ast_to_ir_expr(v),
                    }
                })
                .collect(),
        ),
        Expr::Spread(inner) => ast_to_ir_expr(inner),
        Expr::Arr(items) => IrExpr::Arr(
            items
                .iter()
                .map(|(spread, x)| IrArrItem {
                    spread: *spread,
                    expr: ast_to_ir_expr(x),
                })
                .collect(),
        ),
        Expr::Comp { head, clauses } => IrExpr::Comp {
            head: Box::new(ast_to_ir_expr(head)),
            clauses: clauses
                .iter()
                .map(|c| IrForClause {
                    v: c.v.clone(),
                    iter: ast_to_ir_expr(&c.iter),
                    filters: c.filters.iter().map(|f| ast_to_ir_expr(f)).collect(),
                })
                .collect(),
        },
        Expr::MapComp { key, val, clauses } => IrExpr::MapComp {
            key: Box::new(ast_to_ir_expr(key)),
            val: Box::new(ast_to_ir_expr(val)),
            clauses: clauses
                .iter()
                .map(|c| IrForClause {
                    v: c.v.clone(),
                    iter: ast_to_ir_expr(&c.iter),
                    filters: c.filters.iter().map(|f| ast_to_ir_expr(f)).collect(),
                })
                .collect(),
        },
        Expr::Bin { op, l, r } => IrExpr::Bin {
            op: op.clone(),
            l: Box::new(ast_to_ir_expr(l)),
            r: Box::new(ast_to_ir_expr(r)),
        },
        Expr::Un { op, x } => IrExpr::Un {
            op: op.clone(),
            x: Box::new(ast_to_ir_expr(x)),
        },
        Expr::If { c, t, f } => IrExpr::If {
            c: Box::new(ast_to_ir_expr(c)),
            t: Box::new(ast_to_ir_expr(t)),
            f: Box::new(ast_to_ir_expr(f)),
        },
        Expr::Lambda { params, body } => IrExpr::Lambda {
            params: params.clone(),
            body: Box::new(ast_to_ir_expr(body)),
        },
        Expr::Call { fun, args } => IrExpr::Call {
            fun: Box::new(ast_to_ir_expr(fun)),
            args: args.iter().map(|a| ast_to_ir_expr(a)).collect(),
        },
        Expr::Member { x, name, safe } => IrExpr::Member {
            x: Box::new(ast_to_ir_expr(x)),
            name: name.clone(),
            safe: *safe,
        },
        Expr::Index { x, i } => IrExpr::Index {
            x: Box::new(ast_to_ir_expr(x)),
            i: Box::new(ast_to_ir_expr(i)),
        },
        Expr::With { base, patch } => IrExpr::With {
            base: Box::new(ast_to_ir_expr(base)),
            patch: Box::new(ast_to_ir_expr(patch)),
        },
        Expr::Pattern(re) => IrExpr::Pattern(re.clone()),
        Expr::Match { subject, arms } => IrExpr::Match {
            subject: Box::new(ast_to_ir_expr(subject)),
            arms: arms
                .iter()
                .map(|a| IrMatchArm {
                    v: a.v.clone(),
                    ty: a.ty.as_ref().map(|t| ast_to_ir_type(t, None)),
                    body: ast_to_ir_expr(&a.body),
                })
                .collect(),
        },
    }
}

fn ir_to_ast_expr(expr: &IrExpr) -> Expr {
    match expr {
        IrExpr::Lit(v) => Expr::Lit(scalar_to_value(v)),
        IrExpr::Quantity { num, unit } => Expr::UnitLit {
            num: num.parse::<f64>().expect("validated quantity num"),
            unit: unit.clone(),
        },
        IrExpr::Template(parts) => Expr::Template(ir_to_ast_template(parts)),
        IrExpr::Name(n) => Expr::Name(n.clone()),
        IrExpr::Ctx(n) => Expr::Ctx(n.clone()),
        IrExpr::Referrers { ty, member } => Expr::Referrers {
            ty: ty.clone(),
            member: member.clone(),
        },
        IrExpr::Obj(entries) => Expr::Obj(
            entries
                .iter()
                .map(|en| match en {
                    IrObjEntry::Kv { key, val } => (key.clone(), Rc::new(ir_to_ast_expr(val))),
                    IrObjEntry::Spread(ex) => (
                        "...".to_string(),
                        Rc::new(Expr::Spread(Rc::new(ir_to_ast_expr(ex)))),
                    ),
                })
                .collect(),
        ),
        IrExpr::Arr(items) => Expr::Arr(
            items
                .iter()
                .map(|it| (it.spread, Rc::new(ir_to_ast_expr(&it.expr))))
                .collect(),
        ),
        IrExpr::Comp { head, clauses } => Expr::Comp {
            head: Rc::new(ir_to_ast_expr(head)),
            clauses: clauses
                .iter()
                .map(|c| ForClause {
                    v: c.v.clone(),
                    iter: Rc::new(ir_to_ast_expr(&c.iter)),
                    filters: c
                        .filters
                        .iter()
                        .map(|f| Rc::new(ir_to_ast_expr(f)))
                        .collect(),
                })
                .collect(),
        },
        IrExpr::MapComp { key, val, clauses } => Expr::MapComp {
            key: Rc::new(ir_to_ast_expr(key)),
            val: Rc::new(ir_to_ast_expr(val)),
            clauses: clauses
                .iter()
                .map(|c| ForClause {
                    v: c.v.clone(),
                    iter: Rc::new(ir_to_ast_expr(&c.iter)),
                    filters: c
                        .filters
                        .iter()
                        .map(|f| Rc::new(ir_to_ast_expr(f)))
                        .collect(),
                })
                .collect(),
        },
        IrExpr::Bin { op, l, r } => Expr::Bin {
            op: op.clone(),
            l: Rc::new(ir_to_ast_expr(l)),
            r: Rc::new(ir_to_ast_expr(r)),
        },
        IrExpr::Un { op, x } => Expr::Un {
            op: op.clone(),
            x: Rc::new(ir_to_ast_expr(x)),
        },
        IrExpr::If { c, t, f } => Expr::If {
            c: Rc::new(ir_to_ast_expr(c)),
            t: Rc::new(ir_to_ast_expr(t)),
            f: Rc::new(ir_to_ast_expr(f)),
        },
        IrExpr::Lambda { params, body } => Expr::Lambda {
            params: params.clone(),
            body: Rc::new(ir_to_ast_expr(body)),
        },
        IrExpr::Call { fun, args } => Expr::Call {
            fun: Rc::new(ir_to_ast_expr(fun)),
            args: args.iter().map(|a| Rc::new(ir_to_ast_expr(a))).collect(),
        },
        IrExpr::Member { x, name, safe } => Expr::Member {
            x: Rc::new(ir_to_ast_expr(x)),
            name: name.clone(),
            safe: *safe,
        },
        IrExpr::Index { x, i } => Expr::Index {
            x: Rc::new(ir_to_ast_expr(x)),
            i: Rc::new(ir_to_ast_expr(i)),
        },
        IrExpr::With { base, patch } => Expr::With {
            base: Rc::new(ir_to_ast_expr(base)),
            patch: Rc::new(ir_to_ast_expr(patch)),
        },
        IrExpr::Pattern(re) => Expr::Pattern(re.clone()),
        IrExpr::Match { subject, arms } => Expr::Match {
            subject: Rc::new(ir_to_ast_expr(subject)),
            arms: arms
                .iter()
                .map(|a| MatchArm {
                    v: a.v.clone(),
                    ty: a.ty.as_ref().map(ir_to_ast_type),
                    body: Rc::new(ir_to_ast_expr(&a.body)),
                })
                .collect(),
        },
    }
}

fn ast_to_ir_member(mem: &MemberAst, source: Option<&str>) -> IrMember {
    let body = match mem {
        MemberAst::Value {
            name,
            opt,
            ty,
            dflt,
            ..
        } => {
            if let Some(d) = dflt {
                IrMemberBody::Defaulted {
                    name: name.clone(),
                    ty: ast_to_ir_type(ty, source),
                    expr: ast_to_ir_expr(d),
                }
            } else if *opt {
                IrMemberBody::Optional {
                    name: name.clone(),
                    ty: ast_to_ir_type(ty, source),
                }
            } else {
                IrMemberBody::Required {
                    name: name.clone(),
                    ty: ast_to_ir_type(ty, source),
                }
            }
        }
        MemberAst::Derived {
            name,
            ty,
            expr,
            hidden,
            ..
        } => {
            if *hidden {
                IrMemberBody::Hidden {
                    name: name.clone(),
                    ty: ty.as_ref().map(|t| ast_to_ir_type(t, source)),
                    expr: ast_to_ir_expr(expr),
                }
            } else {
                IrMemberBody::Derived {
                    name: name.clone(),
                    ty: ty.as_ref().map(|t| ast_to_ir_type(t, source)),
                    expr: ast_to_ir_expr(expr),
                }
            }
        }
        MemberAst::Context { variable, ty, .. } => IrMemberBody::Context {
            variable: variable.clone(),
            ty: ast_to_ir_type(ty, source),
        },
        MemberAst::Assert {
            name, cond, tail, ..
        } => IrMemberBody::Assert {
            name: name.clone(),
            cond: ast_to_ir_expr(cond),
            tail: tail.as_ref().map(ast_to_ir_tail),
        },
        MemberAst::When { cond, body, .. } => IrMemberBody::When {
            cond: ast_to_ir_expr(cond),
            body: body.iter().map(|b| ast_to_ir_member(b, source)).collect(),
        },
    };
    IrMember {
        body,
        annotations: mem
            .annotations()
            .iter()
            .map(|a| ast_to_ir_ann(a, source))
            .collect(),
        origin: loc_to_origin(mem.loc(), source),
    }
}

fn ir_to_ast_member(mem: &IrMember) -> MemberAst {
    let annotations: Vec<Annotation> = mem.annotations.iter().map(ir_to_ast_ann).collect();
    let loc = origin_to_loc(mem.origin.as_ref());
    match &mem.body {
        IrMemberBody::Required { name, ty } => MemberAst::Value {
            name: name.clone(),
            opt: false,
            ty: ir_to_ast_type(ty),
            dflt: None,
            annotations,
            loc,
        },
        IrMemberBody::Optional { name, ty } => MemberAst::Value {
            name: name.clone(),
            opt: true,
            ty: ir_to_ast_type(ty),
            dflt: None,
            annotations,
            loc,
        },
        IrMemberBody::Defaulted { name, ty, expr } => MemberAst::Value {
            name: name.clone(),
            opt: true,
            ty: ir_to_ast_type(ty),
            dflt: Some(Rc::new(ir_to_ast_expr(expr))),
            annotations,
            loc,
        },
        IrMemberBody::Derived { name, ty, expr } => MemberAst::Derived {
            name: name.clone(),
            ty: ty.as_ref().map(ir_to_ast_type),
            expr: Rc::new(ir_to_ast_expr(expr)),
            hidden: false,
            annotations,
            loc,
        },
        IrMemberBody::Hidden { name, ty, expr } => MemberAst::Derived {
            name: name.clone(),
            ty: ty.as_ref().map(ir_to_ast_type),
            expr: Rc::new(ir_to_ast_expr(expr)),
            hidden: true,
            annotations,
            loc,
        },
        IrMemberBody::Context { variable, ty } => MemberAst::Context {
            variable: variable.clone(),
            ty: ir_to_ast_type(ty),
            annotations,
            loc,
        },
        IrMemberBody::Assert { name, cond, tail } => MemberAst::Assert {
            name: name.clone(),
            cond: Rc::new(ir_to_ast_expr(cond)),
            tail: tail.as_ref().map(ir_to_ast_tail),
            annotations,
            loc,
        },
        IrMemberBody::When { cond, body } => MemberAst::When {
            cond: Rc::new(ir_to_ast_expr(cond)),
            body: body.iter().map(ir_to_ast_member).collect(),
            annotations,
            loc,
        },
    }
}

fn ast_to_ir_type(t: &TypeAst, source: Option<&str>) -> IrType {
    match t {
        TypeAst::Prim { name, .. } => IrType::Prim(name.clone()),
        TypeAst::Lit { v, .. } => IrType::Lit(scalar_from_value(v)),
        TypeAst::Range { lo, hi, excl, .. } => IrType::Range {
            lo: bound_from_value(lo, false),
            hi: bound_from_value(hi, false),
            excl: *excl,
        },
        TypeAst::Pattern { re, .. } => IrType::Pattern(re.clone()),
        TypeAst::Record { members, open, .. } => IrType::Record {
            members: members
                .iter()
                .map(|m| ast_to_ir_member(m, source))
                .collect(),
            open: *open,
        },
        TypeAst::Map { key, val, .. } => IrType::Map {
            key: Box::new(ast_to_ir_type(key, source)),
            val: Box::new(ast_to_ir_type(val, source)),
        },
        TypeAst::Array {
            elem, lo, hi, excl, ..
        } => IrType::Array {
            elem: Box::new(ast_to_ir_type(elem, source)),
            lo: lo.as_ref().map(|v| bound_from_value(v, true)),
            hi: hi.as_ref().map(|v| bound_from_value(v, true)),
            excl: *excl,
        },
        TypeAst::Union { arms, .. } => {
            IrType::Union(arms.iter().map(|a| ast_to_ir_type(a, source)).collect())
        }
        TypeAst::Isect { arms, .. } => {
            IrType::Isect(arms.iter().map(|a| ast_to_ir_type(a, source)).collect())
        }
        TypeAst::Func { params, ret, .. } => IrType::Func {
            params: params.iter().map(|p| ast_to_ir_type(p, source)).collect(),
            ret: Box::new(ast_to_ir_type(ret, source)),
        },
        TypeAst::Named {
            name,
            args,
            preds,
            ext,
            ..
        } => IrType::Named {
            name: name.clone(),
            args: args.iter().map(|a| ast_to_ir_type(a, source)).collect(),
            preds: preds
                .as_ref()
                .map(|ps| ps.iter().map(|p| ast_to_ir_expr(p)).collect())
                .unwrap_or_default(),
            ext: ext.as_ref().map(|e| Box::new(ast_to_ir_type(e, source))),
        },
    }
}

fn ir_to_ast_type(t: &IrType) -> TypeAst {
    match t {
        IrType::Prim(name) => TypeAst::Prim {
            name: name.clone(),
            loc: None,
        },
        IrType::Lit(v) => TypeAst::Lit {
            v: scalar_to_value(v),
            loc: None,
        },
        IrType::Range { lo, hi, excl } => TypeAst::Range {
            lo: bound_to_value(lo),
            hi: bound_to_value(hi),
            excl: *excl,
            loc: None,
        },
        IrType::Pattern(re) => TypeAst::Pattern {
            re: re.clone(),
            loc: None,
        },
        IrType::Record { members, open } => TypeAst::Record {
            members: members.iter().map(ir_to_ast_member).collect(),
            open: *open,
            loc: None,
        },
        IrType::Map { key, val } => TypeAst::Map {
            key: Box::new(ir_to_ast_type(key)),
            val: Box::new(ir_to_ast_type(val)),
            loc: None,
        },
        IrType::Array { elem, lo, hi, excl } => TypeAst::Array {
            elem: Box::new(ir_to_ast_type(elem)),
            lo: lo.as_ref().map(bound_to_value),
            hi: hi.as_ref().map(bound_to_value),
            excl: *excl,
            loc: None,
        },
        IrType::Union(arms) => TypeAst::Union {
            arms: arms.iter().map(ir_to_ast_type).collect(),
            loc: None,
        },
        IrType::Isect(arms) => TypeAst::Isect {
            arms: arms.iter().map(ir_to_ast_type).collect(),
            loc: None,
        },
        IrType::Func { params, ret } => TypeAst::Func {
            params: params.iter().map(ir_to_ast_type).collect(),
            ret: Box::new(ir_to_ast_type(ret)),
            loc: None,
        },
        IrType::Named {
            name,
            args,
            preds,
            ext,
        } => TypeAst::Named {
            name: name.clone(),
            args: args.iter().map(ir_to_ast_type).collect(),
            preds: if preds.is_empty() {
                None
            } else {
                Some(preds.iter().map(|p| Rc::new(ir_to_ast_expr(p))).collect())
            },
            ext: ext.as_ref().map(|e| Box::new(ir_to_ast_type(e))),
            loc: None,
        },
    }
}

fn ast_to_ir_decl(
    decl: &Decl,
    source: Option<&str>,
    import_rewrites: Option<&HashMap<String, String>>,
) -> IrDecl {
    let body = match &decl.body {
        DeclBody::Type {
            name,
            params,
            ty,
            tail,
        } => IrDeclBody::Type {
            name: name.clone(),
            params: params
                .iter()
                .map(|p| IrTypeParam {
                    name: p.name.clone(),
                    ty: p.ty.as_ref().map(|t| ast_to_ir_type(t, source)),
                })
                .collect(),
            ty: ast_to_ir_type(ty, source),
            tail: tail.as_ref().map(ast_to_ir_tail),
        },
        DeclBody::Const { name, ty, expr } => IrDeclBody::Const {
            name: name.clone(),
            ty: ty.as_ref().map(|t| ast_to_ir_type(t, source)),
            expr: ast_to_ir_expr(expr),
        },
        DeclBody::Func {
            name,
            params,
            ret,
            body,
        } => IrDeclBody::Func {
            name: name.clone(),
            params: params
                .iter()
                .map(|p| IrTypedParam {
                    name: p.name.clone(),
                    ty: ast_to_ir_type(p.ty.as_ref().expect("func parameter missing type"), source),
                })
                .collect(),
            ret: ret.as_ref().map(|t| ast_to_ir_type(t, source)),
            body: ast_to_ir_expr(body),
        },
        DeclBody::Output { name, ty, expr } => IrDeclBody::Output {
            name: name.clone(),
            ty: ast_to_ir_type(ty, source),
            expr: ast_to_ir_expr(expr),
        },
        DeclBody::Input { name, ty, fallback } => IrDeclBody::Input {
            name: name.clone(),
            ty: ast_to_ir_type(ty, source),
            fallback: fallback.as_ref().map(|f| ast_to_ir_expr(f)),
        },
        DeclBody::Diagnostic {
            name,
            params,
            severity,
            template,
        } => IrDeclBody::Diagnostic {
            name: name.clone(),
            params: params
                .iter()
                .map(|p| IrTypedParam {
                    name: p.name.clone(),
                    ty: ast_to_ir_type(
                        p.ty.as_ref().expect("diagnostic parameter missing type"),
                        source,
                    ),
                })
                .collect(),
            severity: IrSeverity::parse_str(severity).unwrap_or(IrSeverity::Error),
            template: ast_to_ir_template(template),
        },
        DeclBody::Dimension { name, terms } => IrDeclBody::Dimension {
            name: name.clone(),
            terms: terms.as_ref().map(|ts| {
                ts.iter()
                    .map(|(tn, exp)| IrDimTerm {
                        name: tn.clone(),
                        exp: *exp,
                    })
                    .collect()
            }),
        },
        DeclBody::Unit {
            name,
            dim,
            factor,
            base,
        } => IrDeclBody::Unit {
            name: name.clone(),
            dim: dim.clone(),
            factor: factor.as_ref().map(|f| ast_to_ir_expr(f)),
            base: base.clone(),
        },
        DeclBody::Import { from, names, ns } => IrDeclBody::Import {
            from: import_rewrites
                .and_then(|m| m.get(from))
                .cloned()
                .unwrap_or_else(|| from.clone()),
            names: names.as_ref().map(|ns| {
                ns.iter()
                    .map(|it| IrImportItem {
                        name: it.name.clone(),
                        alias: it.alias.clone(),
                    })
                    .collect()
            }),
            ns: ns.clone(),
        },
        DeclBody::ReExport { from, names } => IrDeclBody::ReExport {
            from: import_rewrites
                .and_then(|m| m.get(from))
                .cloned()
                .unwrap_or_else(|| from.clone()),
            names: names
                .iter()
                .map(|it| IrImportItem {
                    name: it.name.clone(),
                    alias: it.alias.clone(),
                })
                .collect(),
        },
    };
    IrDecl {
        body,
        exported: decl.exported,
        annotations: decl
            .annotations
            .iter()
            .map(|a| ast_to_ir_ann(a, source))
            .collect(),
        origin: loc_to_origin(decl.loc, source),
    }
}

fn ir_to_ast_decl(decl: &IrDecl) -> Decl {
    let body = match &decl.body {
        IrDeclBody::Type {
            name,
            params,
            ty,
            tail,
        } => DeclBody::Type {
            name: name.clone(),
            params: params
                .iter()
                .map(|p| Param {
                    name: p.name.clone(),
                    ty: p.ty.as_ref().map(ir_to_ast_type),
                })
                .collect(),
            ty: ir_to_ast_type(ty),
            tail: tail.as_ref().map(ir_to_ast_tail),
        },
        IrDeclBody::Const { name, ty, expr } => DeclBody::Const {
            name: name.clone(),
            ty: ty.as_ref().map(ir_to_ast_type),
            expr: Rc::new(ir_to_ast_expr(expr)),
        },
        IrDeclBody::Func {
            name,
            params,
            ret,
            body,
        } => DeclBody::Func {
            name: name.clone(),
            params: params
                .iter()
                .map(|p| Param {
                    name: p.name.clone(),
                    ty: Some(ir_to_ast_type(&p.ty)),
                })
                .collect(),
            ret: ret.as_ref().map(ir_to_ast_type),
            body: Rc::new(ir_to_ast_expr(body)),
        },
        IrDeclBody::Output { name, ty, expr } => DeclBody::Output {
            name: name.clone(),
            ty: ir_to_ast_type(ty),
            expr: Rc::new(ir_to_ast_expr(expr)),
        },
        IrDeclBody::Input { name, ty, fallback } => DeclBody::Input {
            name: name.clone(),
            ty: ir_to_ast_type(ty),
            fallback: fallback.as_ref().map(|f| Rc::new(ir_to_ast_expr(f))),
        },
        IrDeclBody::Diagnostic {
            name,
            params,
            severity,
            template,
        } => DeclBody::Diagnostic {
            name: name.clone(),
            params: params
                .iter()
                .map(|p| Param {
                    name: p.name.clone(),
                    ty: Some(ir_to_ast_type(&p.ty)),
                })
                .collect(),
            severity: severity.as_str().to_string(),
            template: ir_to_ast_template(template),
        },
        IrDeclBody::Dimension { name, terms } => DeclBody::Dimension {
            name: name.clone(),
            terms: terms
                .as_ref()
                .map(|ts| ts.iter().map(|t| (t.name.clone(), t.exp)).collect()),
        },
        IrDeclBody::Unit {
            name,
            dim,
            factor,
            base,
        } => DeclBody::Unit {
            name: name.clone(),
            dim: dim.clone(),
            factor: factor.as_ref().map(|f| Rc::new(ir_to_ast_expr(f))),
            base: base.clone(),
        },
        IrDeclBody::Import { from, names, ns } => DeclBody::Import {
            from: from.clone(),
            names: names.as_ref().map(|ns| {
                ns.iter()
                    .map(|it| ImportItem {
                        name: it.name.clone(),
                        alias: it.alias.clone(),
                    })
                    .collect()
            }),
            ns: ns.clone(),
        },
        IrDeclBody::ReExport { from, names } => DeclBody::ReExport {
            from: from.clone(),
            names: names
                .iter()
                .map(|it| ImportItem {
                    name: it.name.clone(),
                    alias: it.alias.clone(),
                })
                .collect(),
        },
    };
    Decl {
        body,
        exported: decl.exported,
        annotations: decl.annotations.iter().map(ir_to_ast_ann).collect(),
        loc: origin_to_loc(decl.origin.as_ref()),
    }
}

/// Lower parsed AST declarations (`&[Decl]`) into an [`IrModule`].
pub fn ast_to_ir_module(
    id: &str,
    decls: &[Decl],
    source: Option<&str>,
    import_rewrites: Option<&HashMap<String, String>>,
) -> IrModule {
    IrModule {
        id: id.to_string(),
        declarations: decls
            .iter()
            .map(|d| ast_to_ir_decl(d, source, import_rewrites))
            .collect(),
        origin: source.map(|s| IrOrigin {
            source: s.to_string(),
            line: None,
            col: None,
            end_line: None,
            end_col: None,
        }),
    }
}

/// Lower an [`IrModule`] into internal AST declarations (`Vec<Decl>`).
pub fn ir_to_decls(mod_ir: &IrModule) -> Vec<Decl> {
    mod_ir.declarations.iter().map(ir_to_ast_decl).collect()
}

fn strip_origin_in_ann(a: &IrAnnotation) -> IrAnnotation {
    IrAnnotation {
        name: a.name.clone(),
        args: a.args.clone(),
        origin: None,
    }
}

fn strip_origin_in_member(m: &IrMember) -> IrMember {
    let body = match &m.body {
        IrMemberBody::Required { name, ty } => IrMemberBody::Required {
            name: name.clone(),
            ty: strip_origin_in_type(ty),
        },
        IrMemberBody::Optional { name, ty } => IrMemberBody::Optional {
            name: name.clone(),
            ty: strip_origin_in_type(ty),
        },
        IrMemberBody::Defaulted { name, ty, expr } => IrMemberBody::Defaulted {
            name: name.clone(),
            ty: strip_origin_in_type(ty),
            expr: expr.clone(),
        },
        IrMemberBody::Derived { name, ty, expr } => IrMemberBody::Derived {
            name: name.clone(),
            ty: ty.as_ref().map(strip_origin_in_type),
            expr: expr.clone(),
        },
        IrMemberBody::Hidden { name, ty, expr } => IrMemberBody::Hidden {
            name: name.clone(),
            ty: ty.as_ref().map(strip_origin_in_type),
            expr: expr.clone(),
        },
        IrMemberBody::Context { variable, ty } => IrMemberBody::Context {
            variable: variable.clone(),
            ty: strip_origin_in_type(ty),
        },
        IrMemberBody::Assert { name, cond, tail } => IrMemberBody::Assert {
            name: name.clone(),
            cond: cond.clone(),
            tail: tail.clone(),
        },
        IrMemberBody::When { cond, body } => IrMemberBody::When {
            cond: cond.clone(),
            body: body.iter().map(strip_origin_in_member).collect(),
        },
    };
    IrMember {
        body,
        annotations: m.annotations.iter().map(strip_origin_in_ann).collect(),
        origin: None,
    }
}

fn strip_origin_in_type(t: &IrType) -> IrType {
    match t {
        IrType::Record { members, open } => IrType::Record {
            members: members.iter().map(strip_origin_in_member).collect(),
            open: *open,
        },
        IrType::Map { key, val } => IrType::Map {
            key: Box::new(strip_origin_in_type(key)),
            val: Box::new(strip_origin_in_type(val)),
        },
        IrType::Array { elem, lo, hi, excl } => IrType::Array {
            elem: Box::new(strip_origin_in_type(elem)),
            lo: lo.clone(),
            hi: hi.clone(),
            excl: *excl,
        },
        IrType::Union(arms) => IrType::Union(arms.iter().map(strip_origin_in_type).collect()),
        IrType::Isect(arms) => IrType::Isect(arms.iter().map(strip_origin_in_type).collect()),
        IrType::Func { params, ret } => IrType::Func {
            params: params.iter().map(strip_origin_in_type).collect(),
            ret: Box::new(strip_origin_in_type(ret)),
        },
        IrType::Named {
            name,
            args,
            preds,
            ext,
        } => IrType::Named {
            name: name.clone(),
            args: args.iter().map(strip_origin_in_type).collect(),
            preds: preds.clone(),
            ext: ext.as_ref().map(|e| Box::new(strip_origin_in_type(e))),
        },
        other => other.clone(),
    }
}

fn strip_origin_in_decl(d: &IrDecl) -> IrDecl {
    let body = match &d.body {
        IrDeclBody::Type {
            name,
            params,
            ty,
            tail,
        } => IrDeclBody::Type {
            name: name.clone(),
            params: params
                .iter()
                .map(|p| IrTypeParam {
                    name: p.name.clone(),
                    ty: p.ty.as_ref().map(strip_origin_in_type),
                })
                .collect(),
            ty: strip_origin_in_type(ty),
            tail: tail.clone(),
        },
        IrDeclBody::Const { name, ty, expr } => IrDeclBody::Const {
            name: name.clone(),
            ty: ty.as_ref().map(strip_origin_in_type),
            expr: expr.clone(),
        },
        IrDeclBody::Func {
            name,
            params,
            ret,
            body,
        } => IrDeclBody::Func {
            name: name.clone(),
            params: params
                .iter()
                .map(|p| IrTypedParam {
                    name: p.name.clone(),
                    ty: strip_origin_in_type(&p.ty),
                })
                .collect(),
            ret: ret.as_ref().map(strip_origin_in_type),
            body: body.clone(),
        },
        IrDeclBody::Output { name, ty, expr } => IrDeclBody::Output {
            name: name.clone(),
            ty: strip_origin_in_type(ty),
            expr: expr.clone(),
        },
        IrDeclBody::Input { name, ty, fallback } => IrDeclBody::Input {
            name: name.clone(),
            ty: strip_origin_in_type(ty),
            fallback: fallback.clone(),
        },
        IrDeclBody::Diagnostic {
            name,
            params,
            severity,
            template,
        } => IrDeclBody::Diagnostic {
            name: name.clone(),
            params: params
                .iter()
                .map(|p| IrTypedParam {
                    name: p.name.clone(),
                    ty: strip_origin_in_type(&p.ty),
                })
                .collect(),
            severity: *severity,
            template: template.clone(),
        },
        other => other.clone(),
    };
    IrDecl {
        body,
        exported: d.exported,
        annotations: d.annotations.iter().map(strip_origin_in_ann).collect(),
        origin: None,
    }
}

/// Return a structurally identical copy of `envelope` with all `origin` provenance fields removed.
pub fn strip_ir_origins(envelope: &IrEnvelope) -> IrEnvelope {
    IrEnvelope {
        ir_version: envelope.ir_version.clone(),
        entry: envelope.entry.clone(),
        modules: envelope
            .modules
            .iter()
            .map(|m| IrModule {
                id: m.id.clone(),
                declarations: m.declarations.iter().map(strip_origin_in_decl).collect(),
                origin: None,
            })
            .collect(),
        extensions: envelope.extensions.clone(),
    }
}

// ---------------- validation & wire deserialization ----------------

pub(crate) struct IrDecoder {
    pub(crate) file: String,
    pub(crate) diags: Vec<CoreDiagnostic>,
}

pub(crate) fn field_map(v: &Value) -> Option<&Vec<(String, Value)>> {
    match v {
        Value::JObj(entries) => Some(entries),
        _ => None,
    }
}

pub(crate) fn get_field<'a>(entries: &'a [(String, Value)], key: &str) -> Option<&'a Value> {
    entries.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
}

pub(crate) fn fail_msg(f: Fail) -> String {
    match f {
        Fail::Eval(e) => e.msg,
        Fail::Taint => "tainted value".into(),
        Fail::Defer => "deferred evaluation".into(),
    }
}

pub(crate) fn as_non_empty_str(v: &Value) -> Option<&str> {
    match v {
        Value::Str(s) if !s.is_empty() => Some(&**s),
        _ => None,
    }
}

fn as_pos_int(v: &Value) -> Option<usize> {
    match v {
        Value::Int(n) => {
            let i = n.to_i64()?;
            if i >= 1 {
                usize::try_from(i).ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

fn as_i32(v: &Value) -> Option<i32> {
    match v {
        Value::Int(n) => n.to_i64().and_then(|x| i32::try_from(x).ok()),
        _ => None,
    }
}

impl IrDecoder {
    pub(crate) fn new(file: &str) -> Self {
        Self {
            file: file.to_string(),
            diags: Vec::new(),
        }
    }

    pub(crate) fn err(&mut self, code: &str, msg: impl Into<String>, path: impl Into<String>) {
        self.diags.push(make_core_diagnostic(
            &self.file,
            IrSeverity::Error,
            msg,
            path,
            Some(code),
            None,
            None,
        ));
    }

    fn read_origin(&mut self, v: &Value, path: &str) -> Option<IrOrigin> {
        let Some(m) = field_map(v) else {
            self.err("E1001", "origin must be an object", path);
            return None;
        };
        let Some(source) = get_field(m, "source").and_then(as_non_empty_str) else {
            self.err(
                "E1001",
                "origin.source must be a non-empty string",
                format!("{path}.source"),
            );
            return None;
        };
        let mut out = IrOrigin {
            source: source.to_string(),
            line: None,
            col: None,
            end_line: None,
            end_col: None,
        };
        for (k, slot) in [
            ("line", &mut out.line),
            ("col", &mut out.col),
            ("end_line", &mut out.end_line),
            ("end_col", &mut out.end_col),
        ] {
            if let Some(raw) = get_field(m, k) {
                if !matches!(raw, Value::Null) {
                    if let Some(p) = as_pos_int(raw) {
                        *slot = Some(p);
                    } else {
                        self.err(
                            "E1001",
                            format!("origin.{k} must be a positive integer"),
                            format!("{path}.{k}"),
                        );
                    }
                }
            }
        }
        Some(out)
    }

    pub(crate) fn read_scalar(&mut self, v: &Value, path: &str) -> Option<IrScalar> {
        let Some(m) = field_map(v) else {
            self.err("E1001", "scalar must be an object", path);
            return None;
        };
        let k = get_field(m, "k").and_then(|x| match x {
            Value::Str(s) => Some(&**s),
            _ => None,
        });
        match k {
            Some("null") => Some(IrScalar::Null),
            Some("bool") => match get_field(m, "v") {
                Some(Value::Bool(b)) => Some(IrScalar::Bool(*b)),
                _ => {
                    self.err(
                        "E1001",
                        "bool scalar value must be boolean",
                        format!("{path}.v"),
                    );
                    None
                }
            },
            Some("string") => match get_field(m, "v") {
                Some(Value::Str(s)) => Some(IrScalar::Str(s.to_string())),
                _ => {
                    self.err(
                        "E1001",
                        "string scalar value must be string",
                        format!("{path}.v"),
                    );
                    None
                }
            },
            Some("int") => match get_field(m, "v") {
                Some(Value::Str(s)) if INT_LEX_RE.is_match(s) => Some(IrScalar::Int(s.to_string())),
                other => {
                    let s = other
                        .map(|x| format!("{x:?}"))
                        .unwrap_or_else(|| "undefined".into());
                    self.err(
                        "E1001",
                        format!("invalid canonical integer scalar: {s}"),
                        format!("{path}.v"),
                    );
                    None
                }
            },
            Some("float") => match get_field(m, "v") {
                Some(Value::Str(s))
                    if FLOAT_LEX_RE.is_match(s)
                        && s.parse::<f64>().map(|n| n.is_finite()).unwrap_or(false) =>
                {
                    Some(IrScalar::Float(s.to_string()))
                }
                Some(Value::Str(s)) => {
                    self.err(
                        "E1001",
                        format!("invalid canonical float scalar: {s}"),
                        format!("{path}.v"),
                    );
                    None
                }
                other => {
                    let s = other
                        .map(|x| format!("{x:?}"))
                        .unwrap_or_else(|| "undefined".into());
                    self.err(
                        "E1001",
                        format!("invalid canonical float scalar: {s}"),
                        format!("{path}.v"),
                    );
                    None
                }
            },
            _ => {
                self.err(
                    "E1001",
                    format!("unknown scalar kind: {}", k.unwrap_or("undefined")),
                    format!("{path}.k"),
                );
                None
            }
        }
    }

    fn read_bound(&mut self, v: &Value, path: &str) -> Option<IrBound> {
        let Some(m) = field_map(v) else {
            self.err("E1001", "bound must be an object", path);
            return None;
        };
        let k = get_field(m, "k").and_then(|x| match x {
            Value::Str(s) => Some(&**s),
            _ => None,
        });
        match k {
            Some("int") => match self.read_scalar(v, path)? {
                IrScalar::Int(s) => Some(IrBound::Int(s)),
                _ => None,
            },
            Some("float") => match self.read_scalar(v, path)? {
                IrScalar::Float(s) => Some(IrBound::Float(s)),
                _ => None,
            },
            Some("const") => match get_field(m, "name").and_then(as_non_empty_str) {
                Some(n) => Some(IrBound::Const(n.to_string())),
                None => {
                    self.err(
                        "E1001",
                        "const bound name must be a non-empty string",
                        format!("{path}.name"),
                    );
                    None
                }
            },
            _ => {
                self.err(
                    "E1001",
                    format!("unknown bound kind: {}", k.unwrap_or("undefined")),
                    format!("{path}.k"),
                );
                None
            }
        }
    }

    fn read_template(&mut self, v: Option<&Value>, path: &str) -> Vec<IrTemplatePart> {
        let Some(Value::JArr(items)) = v else {
            self.err("E1001", "template parts must be an array", path);
            return Vec::new();
        };
        let mut parts = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let ip = format!("{path}[{i}]");
            let Some(m) = field_map(item) else {
                self.err("E1001", "template part must be an object", ip);
                continue;
            };
            let k = get_field(m, "k").and_then(|x| match x {
                Value::Str(s) => Some(&**s),
                _ => None,
            });
            match k {
                Some("text") => match get_field(m, "v") {
                    Some(Value::Str(s)) => parts.push(IrTemplatePart::Text(s.to_string())),
                    _ => self.err(
                        "E1001",
                        "text template part requires string v",
                        format!("{ip}.v"),
                    ),
                },
                Some("expr") => {
                    if let Some(ex) = get_field(m, "expr") {
                        if let Some(parsed) = self.read_expr(ex, &format!("{ip}.expr")) {
                            parts.push(IrTemplatePart::Expr(parsed));
                        }
                    } else {
                        self.err(
                            "E1001",
                            "expression must be an object",
                            format!("{ip}.expr"),
                        );
                    }
                }
                _ => self.err(
                    "E1001",
                    format!("unknown template part kind: {}", k.unwrap_or("undefined")),
                    format!("{ip}.k"),
                ),
            }
        }
        parts
    }

    pub(crate) fn read_tail(&mut self, v: &Value, path: &str) -> Option<IrElseTail> {
        let Some(m) = field_map(v) else {
            self.err("E1001", "else tail must be an object", path);
            return None;
        };
        let t = get_field(m, "t").and_then(|x| match x {
            Value::Str(s) => Some(&**s),
            _ => None,
        });
        match t {
            Some("inline") => {
                let sev = get_field(m, "severity").and_then(|x| match x {
                    Value::Str(s) => IrSeverity::parse_str(s),
                    _ => None,
                });
                let Some(severity) = sev else {
                    self.err("E1001", "invalid severity", format!("{path}.severity"));
                    return None;
                };
                let template =
                    self.read_template(get_field(m, "template"), &format!("{path}.template"));
                Some(IrElseTail::Inline { severity, template })
            }
            Some("ref") => {
                let name = get_field(m, "name").and_then(as_non_empty_str);
                let args = get_field(m, "args").and_then(|x| match x {
                    Value::JArr(a) => Some(a),
                    _ => None,
                });
                let (Some(name), Some(args)) = (name, args) else {
                    self.err("E1001", "ref tail requires name and args array", path);
                    return None;
                };
                let mut out_args = Vec::new();
                for (i, a) in args.iter().enumerate() {
                    if let Some(ax) = self.read_expr(a, &format!("{path}.args[{i}]")) {
                        out_args.push(ax);
                    }
                }
                Some(IrElseTail::Ref {
                    name: name.to_string(),
                    args: out_args,
                })
            }
            _ => {
                self.err(
                    "E1001",
                    format!("unknown tail kind: {}", t.unwrap_or("undefined")),
                    format!("{path}.t"),
                );
                None
            }
        }
    }

    fn read_anns(&mut self, v: &Value, path: &str) -> Vec<IrAnnotation> {
        let Value::JArr(items) = v else {
            self.err("E1001", "annotations must be an array", path);
            return Vec::new();
        };
        let mut out = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let ip = format!("{path}[{i}]");
            let Some(m) = field_map(item) else {
                self.err("E1001", "annotation must be an object", ip);
                continue;
            };
            let name = get_field(m, "name").and_then(as_non_empty_str);
            let args = get_field(m, "args").and_then(|x| match x {
                Value::JArr(a) => Some(a),
                _ => None,
            });
            let (Some(name), Some(args)) = (name, args) else {
                self.err("E1001", "annotation requires name and args array", ip);
                continue;
            };
            let mut out_args = Vec::new();
            for (j, a) in args.iter().enumerate() {
                if let Some(ax) = self.read_expr(a, &format!("{ip}.args[{j}]")) {
                    out_args.push(ax);
                }
            }
            let origin =
                get_field(m, "origin").and_then(|o| self.read_origin(o, &format!("{ip}.origin")));
            out.push(IrAnnotation {
                name: name.to_string(),
                args: out_args,
                origin,
            });
        }
        out
    }

    fn read_clauses(&mut self, v: Option<&Value>, path: &str) -> Vec<IrForClause> {
        let Some(Value::JArr(items)) = v else {
            self.err("E1001", "clauses must be an array", path);
            return Vec::new();
        };
        let mut out = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let ip = format!("{path}[{i}]");
            let Some(m) = field_map(item) else {
                self.err("E1001", "for clause must be an object", ip);
                continue;
            };
            let var_name = get_field(m, "v").and_then(as_non_empty_str);
            if var_name.is_none() {
                self.err(
                    "E1001",
                    "clause variable must be non-empty string",
                    format!("{ip}.v"),
                );
            }
            let iter = match get_field(m, "iter") {
                Some(it) => self.read_expr(it, &format!("{ip}.iter")),
                None => {
                    self.err(
                        "E1001",
                        "expression must be an object",
                        format!("{ip}.iter"),
                    );
                    None
                }
            };
            let Some(Value::JArr(raw_filters)) = get_field(m, "filters") else {
                self.err(
                    "E1001",
                    "clause filters must be an array",
                    format!("{ip}.filters"),
                );
                continue;
            };
            let mut filters = Vec::new();
            for (j, f) in raw_filters.iter().enumerate() {
                if let Some(fx) = self.read_expr(f, &format!("{ip}.filters[{j}]")) {
                    filters.push(fx);
                }
            }
            if let (Some(vn), Some(it)) = (var_name, iter) {
                out.push(IrForClause {
                    v: vn.to_string(),
                    iter: it,
                    filters,
                });
            }
        }
        out
    }

    pub(crate) fn read_expr(&mut self, v: &Value, path: &str) -> Option<IrExpr> {
        let Some(m) = field_map(v) else {
            self.err("E1001", "expression must be an object", path);
            return None;
        };
        let kind = get_field(m, "e").and_then(|x| match x {
            Value::Str(s) => Some(&**s),
            _ => None,
        });
        match kind {
            Some("lit") => {
                let sc = match get_field(m, "value") {
                    Some(val) => self.read_scalar(val, &format!("{path}.value")),
                    None => {
                        self.err("E1001", "scalar must be an object", format!("{path}.value"));
                        None
                    }
                };
                sc.map(IrExpr::Lit)
            }
            Some("quantity") => {
                let num = match get_field(m, "num") {
                    Some(Value::Str(s))
                        if NUM_LEX_RE.is_match(s)
                            && s.parse::<f64>().map(|n| n.is_finite()).unwrap_or(false) =>
                    {
                        s.to_string()
                    }
                    other => {
                        let s = other
                            .map(|x| format!("{x:?}"))
                            .unwrap_or_else(|| "undefined".into());
                        self.err(
                            "E1001",
                            format!("invalid quantity numeric literal: {s}"),
                            format!("{path}.num"),
                        );
                        return None;
                    }
                };
                let Some(unit) = get_field(m, "unit").and_then(as_non_empty_str) else {
                    self.err(
                        "E1001",
                        "quantity unit must be non-empty string",
                        format!("{path}.unit"),
                    );
                    return None;
                };
                Some(IrExpr::Quantity {
                    num,
                    unit: unit.to_string(),
                })
            }
            Some("template") => Some(IrExpr::Template(
                self.read_template(get_field(m, "parts"), &format!("{path}.parts")),
            )),
            Some("name") => {
                let Some(name) = get_field(m, "name").and_then(as_non_empty_str) else {
                    self.err(
                        "E1001",
                        "name expression requires non-empty name",
                        format!("{path}.name"),
                    );
                    return None;
                };
                Some(IrExpr::Name(name.to_string()))
            }
            Some("ctx") => match get_field(m, "name") {
                Some(Value::Str(s)) if is_ctx_name(s) => Some(IrExpr::Ctx(s.to_string())),
                _ => {
                    self.err("E1001", "invalid context variable", format!("{path}.name"));
                    None
                }
            },
            Some("referrers") => {
                let ty = get_field(m, "type").and_then(as_non_empty_str);
                let mem = get_field(m, "member").and_then(as_non_empty_str);
                match (ty, mem) {
                    (Some(t), Some(mname)) => Some(IrExpr::Referrers {
                        ty: t.to_string(),
                        member: mname.to_string(),
                    }),
                    _ => {
                        self.err("E1001", "referrers requires type and member", path);
                        None
                    }
                }
            }
            Some("obj") => {
                let Some(Value::JArr(raw)) = get_field(m, "entries") else {
                    self.err(
                        "E1001",
                        "obj entries must be an array",
                        format!("{path}.entries"),
                    );
                    return None;
                };
                let mut entries = Vec::new();
                for (i, item) in raw.iter().enumerate() {
                    let ep = format!("{path}.entries[{i}]");
                    let Some(em) = field_map(item) else {
                        self.err("E1001", "obj entry must be an object", ep);
                        continue;
                    };
                    let ek = get_field(em, "kind").and_then(|x| match x {
                        Value::Str(s) => Some(&**s),
                        _ => None,
                    });
                    match ek {
                        Some("kv") => {
                            let key = match get_field(em, "key") {
                                Some(Value::Str(s)) => Some(s.to_string()),
                                _ => {
                                    self.err("E1001", "kv key must be string", format!("{ep}.key"));
                                    None
                                }
                            };
                            let val = get_field(em, "val")
                                .and_then(|v| self.read_expr(v, &format!("{ep}.val")));
                            if let (Some(k), Some(v)) = (key, val) {
                                entries.push(IrObjEntry::Kv { key: k, val: v });
                            }
                        }
                        Some("spread") => {
                            if let Some(ex) = get_field(em, "expr")
                                .and_then(|x| self.read_expr(x, &format!("{ep}.expr")))
                            {
                                entries.push(IrObjEntry::Spread(ex));
                            }
                        }
                        _ => self.err(
                            "E1001",
                            format!("unknown obj entry kind: {}", ek.unwrap_or("undefined")),
                            format!("{ep}.kind"),
                        ),
                    }
                }
                Some(IrExpr::Obj(entries))
            }
            Some("arr") => {
                let Some(Value::JArr(raw)) = get_field(m, "items") else {
                    self.err(
                        "E1001",
                        "arr items must be an array",
                        format!("{path}.items"),
                    );
                    return None;
                };
                let mut items = Vec::new();
                for (i, item) in raw.iter().enumerate() {
                    let ip = format!("{path}.items[{i}]");
                    let Some(im) = field_map(item) else {
                        self.err("E1001", "arr item must be an object", ip);
                        continue;
                    };
                    let spread = match get_field(im, "spread") {
                        Some(Value::Bool(b)) => Some(*b),
                        _ => {
                            self.err(
                                "E1001",
                                "arr item spread must be boolean",
                                format!("{ip}.spread"),
                            );
                            None
                        }
                    };
                    let expr = get_field(im, "expr")
                        .and_then(|x| self.read_expr(x, &format!("{ip}.expr")));
                    if let (Some(s), Some(ex)) = (spread, expr) {
                        items.push(IrArrItem {
                            spread: s,
                            expr: ex,
                        });
                    }
                }
                Some(IrExpr::Arr(items))
            }
            Some("comp") => {
                let head =
                    get_field(m, "head").and_then(|h| self.read_expr(h, &format!("{path}.head")));
                let clauses =
                    self.read_clauses(get_field(m, "clauses"), &format!("{path}.clauses"));
                head.map(|h| IrExpr::Comp {
                    head: Box::new(h),
                    clauses,
                })
            }
            Some("mapcomp") => {
                let key =
                    get_field(m, "key").and_then(|k| self.read_expr(k, &format!("{path}.key")));
                let val =
                    get_field(m, "val").and_then(|v| self.read_expr(v, &format!("{path}.val")));
                let clauses =
                    self.read_clauses(get_field(m, "clauses"), &format!("{path}.clauses"));
                match (key, val) {
                    (Some(k), Some(v)) => Some(IrExpr::MapComp {
                        key: Box::new(k),
                        val: Box::new(v),
                        clauses,
                    }),
                    _ => None,
                }
            }
            Some("bin") => {
                let op = get_field(m, "op").and_then(as_non_empty_str);
                if op.is_none() {
                    self.err(
                        "E1001",
                        "bin op must be non-empty string",
                        format!("{path}.op"),
                    );
                }
                let l = get_field(m, "l").and_then(|x| self.read_expr(x, &format!("{path}.l")));
                let r = get_field(m, "r").and_then(|x| self.read_expr(x, &format!("{path}.r")));
                match (op, l, r) {
                    (Some(o), Some(lv), Some(rv)) => Some(IrExpr::Bin {
                        op: o.to_string(),
                        l: Box::new(lv),
                        r: Box::new(rv),
                    }),
                    _ => None,
                }
            }
            Some("un") => {
                let op = get_field(m, "op").and_then(as_non_empty_str);
                if op.is_none() {
                    self.err(
                        "E1001",
                        "un op must be non-empty string",
                        format!("{path}.op"),
                    );
                }
                let x = get_field(m, "x").and_then(|x| self.read_expr(x, &format!("{path}.x")));
                match (op, x) {
                    (Some(o), Some(xv)) => Some(IrExpr::Un {
                        op: o.to_string(),
                        x: Box::new(xv),
                    }),
                    _ => None,
                }
            }
            Some("if") => {
                let c = get_field(m, "c").and_then(|x| self.read_expr(x, &format!("{path}.c")));
                let t = get_field(m, "t").and_then(|x| self.read_expr(x, &format!("{path}.t")));
                let f = get_field(m, "f").and_then(|x| self.read_expr(x, &format!("{path}.f")));
                match (c, t, f) {
                    (Some(cv), Some(tv), Some(fv)) => Some(IrExpr::If {
                        c: Box::new(cv),
                        t: Box::new(tv),
                        f: Box::new(fv),
                    }),
                    _ => None,
                }
            }
            Some("lambda") => {
                let Some(Value::JArr(raw_params)) = get_field(m, "params") else {
                    self.err(
                        "E1001",
                        "lambda params must be non-empty strings",
                        format!("{path}.params"),
                    );
                    return None;
                };
                let mut params = Vec::new();
                for p in raw_params.iter() {
                    if let Some(s) = as_non_empty_str(p) {
                        params.push(s.to_string());
                    } else {
                        self.err(
                            "E1001",
                            "lambda params must be non-empty strings",
                            format!("{path}.params"),
                        );
                        return None;
                    }
                }
                let body =
                    get_field(m, "body").and_then(|b| self.read_expr(b, &format!("{path}.body")));
                body.map(|b| IrExpr::Lambda {
                    params,
                    body: Box::new(b),
                })
            }
            Some("call") => {
                let fun = get_field(m, "fn").and_then(|f| self.read_expr(f, &format!("{path}.fn")));
                let Some(Value::JArr(raw_args)) = get_field(m, "args") else {
                    self.err(
                        "E1001",
                        "call args must be an array",
                        format!("{path}.args"),
                    );
                    return None;
                };
                let mut args = Vec::new();
                for (i, a) in raw_args.iter().enumerate() {
                    if let Some(ax) = self.read_expr(a, &format!("{path}.args[{i}]")) {
                        args.push(ax);
                    }
                }
                fun.map(|f| IrExpr::Call {
                    fun: Box::new(f),
                    args,
                })
            }
            Some("member") => {
                let x = get_field(m, "x").and_then(|v| self.read_expr(v, &format!("{path}.x")));
                let name = get_field(m, "name").and_then(as_non_empty_str);
                if name.is_none() {
                    self.err(
                        "E1001",
                        "member access requires non-empty name",
                        format!("{path}.name"),
                    );
                }
                let safe = match get_field(m, "safe") {
                    None => false,
                    Some(Value::Bool(b)) => *b,
                    _ => {
                        self.err(
                            "E1001",
                            "member safe must be boolean",
                            format!("{path}.safe"),
                        );
                        false
                    }
                };
                match (x, name) {
                    (Some(xv), Some(n)) => Some(IrExpr::Member {
                        x: Box::new(xv),
                        name: n.to_string(),
                        safe,
                    }),
                    _ => None,
                }
            }
            Some("index") => {
                let x = get_field(m, "x").and_then(|v| self.read_expr(v, &format!("{path}.x")));
                let i = get_field(m, "i").and_then(|v| self.read_expr(v, &format!("{path}.i")));
                match (x, i) {
                    (Some(xv), Some(iv)) => Some(IrExpr::Index {
                        x: Box::new(xv),
                        i: Box::new(iv),
                    }),
                    _ => None,
                }
            }
            Some("with") => {
                let base =
                    get_field(m, "base").and_then(|v| self.read_expr(v, &format!("{path}.base")));
                let patch =
                    get_field(m, "patch").and_then(|v| self.read_expr(v, &format!("{path}.patch")));
                match (base, patch) {
                    (Some(b), Some(p)) => Some(IrExpr::With {
                        base: Box::new(b),
                        patch: Box::new(p),
                    }),
                    _ => None,
                }
            }
            Some("pattern") => match get_field(m, "re") {
                Some(Value::Str(s)) => Some(IrExpr::Pattern(s.to_string())),
                _ => {
                    self.err("E1001", "pattern re must be string", format!("{path}.re"));
                    None
                }
            },
            Some("match") => {
                let subject = get_field(m, "subject")
                    .and_then(|s| self.read_expr(s, &format!("{path}.subject")));
                let Some(Value::JArr(raw_arms)) = get_field(m, "arms") else {
                    self.err(
                        "E1001",
                        "match arms must be an array",
                        format!("{path}.arms"),
                    );
                    return None;
                };
                let mut arms = Vec::new();
                for (i, arm) in raw_arms.iter().enumerate() {
                    let ap = format!("{path}.arms[{i}]");
                    let Some(am) = field_map(arm) else {
                        self.err("E1001", "match arm must be an object", ap);
                        continue;
                    };
                    let av = get_field(am, "v").and_then(as_non_empty_str);
                    if av.is_none() {
                        self.err(
                            "E1001",
                            "match arm variable must be non-empty string",
                            format!("{ap}.v"),
                        );
                    }
                    let ty = get_field(am, "type")
                        .and_then(|t| self.read_type(t, &format!("{ap}.type")));
                    let body = get_field(am, "body")
                        .and_then(|b| self.read_expr(b, &format!("{ap}.body")));
                    if let (Some(vn), Some(bv)) = (av, body) {
                        arms.push(IrMatchArm {
                            v: vn.to_string(),
                            ty,
                            body: bv,
                        });
                    }
                }
                subject.map(|s| IrExpr::Match {
                    subject: Box::new(s),
                    arms,
                })
            }
            _ => {
                self.err(
                    "E1001",
                    format!("unknown expression kind: {}", kind.unwrap_or("undefined")),
                    format!("{path}.e"),
                );
                None
            }
        }
    }

    pub(crate) fn read_member(&mut self, v: &Value, path: &str) -> Option<IrMember> {
        let Some(m) = field_map(v) else {
            self.err("E1001", "member must be an object", path);
            return None;
        };
        let kind = get_field(m, "m").and_then(|x| match x {
            Value::Str(s) => Some(&**s),
            _ => None,
        });
        let body = match kind {
            Some("required") | Some("optional") => {
                let name = get_field(m, "name").and_then(as_non_empty_str);
                if name.is_none() {
                    self.err(
                        "E1001",
                        "member name must be non-empty string",
                        format!("{path}.name"),
                    );
                }
                let ty =
                    get_field(m, "type").and_then(|t| self.read_type(t, &format!("{path}.type")));
                match (name, ty) {
                    (Some(n), Some(t)) if kind == Some("required") => {
                        Some(IrMemberBody::Required {
                            name: n.to_string(),
                            ty: t,
                        })
                    }
                    (Some(n), Some(t)) => Some(IrMemberBody::Optional {
                        name: n.to_string(),
                        ty: t,
                    }),
                    _ => None,
                }
            }
            Some("defaulted") => {
                let name = get_field(m, "name").and_then(as_non_empty_str);
                if name.is_none() {
                    self.err(
                        "E1001",
                        "member name must be non-empty string",
                        format!("{path}.name"),
                    );
                }
                let ty =
                    get_field(m, "type").and_then(|t| self.read_type(t, &format!("{path}.type")));
                let expr =
                    get_field(m, "expr").and_then(|x| self.read_expr(x, &format!("{path}.expr")));
                match (name, ty, expr) {
                    (Some(n), Some(t), Some(ex)) => Some(IrMemberBody::Defaulted {
                        name: n.to_string(),
                        ty: t,
                        expr: ex,
                    }),
                    _ => None,
                }
            }
            Some("derived") | Some("hidden") => {
                let name = get_field(m, "name").and_then(as_non_empty_str);
                if name.is_none() {
                    self.err(
                        "E1001",
                        "member name must be non-empty string",
                        format!("{path}.name"),
                    );
                }
                let ty =
                    get_field(m, "type").and_then(|t| self.read_type(t, &format!("{path}.type")));
                let expr =
                    get_field(m, "expr").and_then(|x| self.read_expr(x, &format!("{path}.expr")));
                match (name, expr) {
                    (Some(n), Some(ex)) if kind == Some("derived") => Some(IrMemberBody::Derived {
                        name: n.to_string(),
                        ty,
                        expr: ex,
                    }),
                    (Some(n), Some(ex)) => Some(IrMemberBody::Hidden {
                        name: n.to_string(),
                        ty,
                        expr: ex,
                    }),
                    _ => None,
                }
            }
            Some("context") => {
                let var = get_field(m, "variable").and_then(|x| match x {
                    Value::Str(s) if is_decl_ctx_var(s) => Some(&**s),
                    _ => None,
                });
                if var.is_none() {
                    self.err(
                        "E1001",
                        "invalid context declaration variable",
                        format!("{path}.variable"),
                    );
                }
                let ty =
                    get_field(m, "type").and_then(|t| self.read_type(t, &format!("{path}.type")));
                match (var, ty) {
                    (Some(vr), Some(t)) => Some(IrMemberBody::Context {
                        variable: vr.to_string(),
                        ty: t,
                    }),
                    _ => None,
                }
            }
            Some("assert") => {
                let name = get_field(m, "name").and_then(as_non_empty_str);
                if name.is_none() {
                    self.err(
                        "E1001",
                        "assert name must be non-empty string",
                        format!("{path}.name"),
                    );
                }
                let cond =
                    get_field(m, "cond").and_then(|x| self.read_expr(x, &format!("{path}.cond")));
                let tail =
                    get_field(m, "tail").and_then(|t| self.read_tail(t, &format!("{path}.tail")));
                match (name, cond) {
                    (Some(n), Some(c)) => Some(IrMemberBody::Assert {
                        name: n.to_string(),
                        cond: c,
                        tail,
                    }),
                    _ => None,
                }
            }
            Some("when") => {
                let cond =
                    get_field(m, "cond").and_then(|x| self.read_expr(x, &format!("{path}.cond")));
                let Some(Value::JArr(raw_body)) = get_field(m, "body") else {
                    self.err(
                        "E1001",
                        "when body must be an array",
                        format!("{path}.body"),
                    );
                    return None;
                };
                let mut body = Vec::new();
                for (i, bm) in raw_body.iter().enumerate() {
                    if let Some(mem) = self.read_member(bm, &format!("{path}.body[{i}]")) {
                        body.push(mem);
                    }
                }
                cond.map(|c| IrMemberBody::When { cond: c, body })
            }
            _ => {
                self.err(
                    "E1001",
                    format!("unknown member kind: {}", kind.unwrap_or("undefined")),
                    format!("{path}.m"),
                );
                return None;
            }
        };
        let body = body?;
        let annotations = get_field(m, "annotations")
            .map(|a| self.read_anns(a, &format!("{path}.annotations")))
            .unwrap_or_default();
        let origin =
            get_field(m, "origin").and_then(|o| self.read_origin(o, &format!("{path}.origin")));
        Some(IrMember {
            body,
            annotations,
            origin,
        })
    }

    pub(crate) fn read_type(&mut self, v: &Value, path: &str) -> Option<IrType> {
        let Some(m) = field_map(v) else {
            self.err("E1001", "type must be an object", path);
            return None;
        };
        let kind = get_field(m, "k").and_then(|x| match x {
            Value::Str(s) => Some(&**s),
            _ => None,
        });
        match kind {
            Some("prim") => match get_field(m, "name") {
                Some(Value::Str(s)) if is_prim_name(s) => Some(IrType::Prim(s.to_string())),
                _ => {
                    self.err("E1001", "unknown primitive type", format!("{path}.name"));
                    None
                }
            },
            Some("lit") => get_field(m, "value")
                .and_then(|val| self.read_scalar(val, &format!("{path}.value")))
                .map(IrType::Lit),
            Some("range") => {
                let lo = get_field(m, "lo").and_then(|b| self.read_bound(b, &format!("{path}.lo")));
                let hi = get_field(m, "hi").and_then(|b| self.read_bound(b, &format!("{path}.hi")));
                let excl = match get_field(m, "excl") {
                    Some(Value::Bool(b)) => Some(*b),
                    _ => {
                        self.err(
                            "E1001",
                            "range excl must be boolean",
                            format!("{path}.excl"),
                        );
                        None
                    }
                };
                match (lo, hi, excl) {
                    (Some(l), Some(h), Some(ex)) => Some(IrType::Range {
                        lo: l,
                        hi: h,
                        excl: ex,
                    }),
                    _ => None,
                }
            }
            Some("pattern") => match get_field(m, "re") {
                Some(Value::Str(s)) => Some(IrType::Pattern(s.to_string())),
                _ => {
                    self.err(
                        "E1001",
                        "pattern type requires string re",
                        format!("{path}.re"),
                    );
                    None
                }
            },
            Some("record") => {
                let raw_members = get_field(m, "members").and_then(|x| match x {
                    Value::JArr(a) => Some(a),
                    _ => None,
                });
                let open = get_field(m, "open").and_then(|x| match x {
                    Value::Bool(b) => Some(*b),
                    _ => None,
                });
                let (Some(raw_members), Some(open)) = (raw_members, open) else {
                    self.err(
                        "E1001",
                        "record type requires members array and boolean open",
                        path,
                    );
                    return None;
                };
                let mut members = Vec::new();
                for (i, rm) in raw_members.iter().enumerate() {
                    if let Some(mem) = self.read_member(rm, &format!("{path}.members[{i}]")) {
                        members.push(mem);
                    }
                }
                Some(IrType::Record { members, open })
            }
            Some("map") => {
                let key =
                    get_field(m, "key").and_then(|k| self.read_type(k, &format!("{path}.key")));
                let val =
                    get_field(m, "val").and_then(|v| self.read_type(v, &format!("{path}.val")));
                match (key, val) {
                    (Some(k), Some(v)) => Some(IrType::Map {
                        key: Box::new(k),
                        val: Box::new(v),
                    }),
                    _ => None,
                }
            }
            Some("array") => {
                let elem =
                    get_field(m, "elem").and_then(|e| self.read_type(e, &format!("{path}.elem")));
                let lo = get_field(m, "lo").and_then(|b| self.read_bound(b, &format!("{path}.lo")));
                let hi = get_field(m, "hi").and_then(|b| self.read_bound(b, &format!("{path}.hi")));
                let excl = match get_field(m, "excl") {
                    None => false,
                    Some(Value::Bool(b)) => *b,
                    _ => {
                        self.err(
                            "E1001",
                            "array excl must be boolean",
                            format!("{path}.excl"),
                        );
                        false
                    }
                };
                elem.map(|e| IrType::Array {
                    elem: Box::new(e),
                    lo,
                    hi,
                    excl,
                })
            }
            Some("union") | Some("isect") => {
                let Some(Value::JArr(raw_arms)) = get_field(m, "arms") else {
                    self.err(
                        "E1001",
                        format!("{} arms must be an array", kind.unwrap()),
                        format!("{path}.arms"),
                    );
                    return None;
                };
                let mut arms = Vec::new();
                for (i, a) in raw_arms.iter().enumerate() {
                    if let Some(at) = self.read_type(a, &format!("{path}.arms[{i}]")) {
                        arms.push(at);
                    }
                }
                if kind == Some("union") {
                    Some(IrType::Union(arms))
                } else {
                    Some(IrType::Isect(arms))
                }
            }
            Some("func") => {
                let Some(Value::JArr(raw_params)) = get_field(m, "params") else {
                    self.err(
                        "E1001",
                        "func params must be an array",
                        format!("{path}.params"),
                    );
                    return None;
                };
                let mut params = Vec::new();
                for (i, p) in raw_params.iter().enumerate() {
                    if let Some(pt) = self.read_type(p, &format!("{path}.params[{i}]")) {
                        params.push(pt);
                    }
                }
                let ret =
                    get_field(m, "ret").and_then(|r| self.read_type(r, &format!("{path}.ret")));
                ret.map(|r| IrType::Func {
                    params,
                    ret: Box::new(r),
                })
            }
            Some("named") => {
                let name = get_field(m, "name").and_then(as_non_empty_str);
                if name.is_none() {
                    self.err(
                        "E1001",
                        "named type requires non-empty name",
                        format!("{path}.name"),
                    );
                }
                let mut args = Vec::new();
                if let Some(ra) = get_field(m, "args") {
                    if let Value::JArr(raw_args) = ra {
                        for (i, a) in raw_args.iter().enumerate() {
                            if let Some(at) = self.read_type(a, &format!("{path}.args[{i}]")) {
                                args.push(at);
                            }
                        }
                    } else {
                        self.err(
                            "E1001",
                            "named args must be an array",
                            format!("{path}.args"),
                        );
                    }
                }
                let mut preds = Vec::new();
                if let Some(rp) = get_field(m, "preds") {
                    if let Value::JArr(raw_preds) = rp {
                        for (i, p) in raw_preds.iter().enumerate() {
                            if let Some(px) = self.read_expr(p, &format!("{path}.preds[{i}]")) {
                                preds.push(px);
                            }
                        }
                    } else {
                        self.err(
                            "E1001",
                            "named preds must be an array",
                            format!("{path}.preds"),
                        );
                    }
                }
                let ext = get_field(m, "ext")
                    .and_then(|e| self.read_type(e, &format!("{path}.ext")))
                    .map(Box::new);
                name.map(|n| IrType::Named {
                    name: n.to_string(),
                    args,
                    preds,
                    ext,
                })
            }
            _ => {
                self.err(
                    "E1001",
                    format!("unknown type kind: {}", kind.unwrap_or("undefined")),
                    format!("{path}.k"),
                );
                None
            }
        }
    }

    fn read_import_items(&mut self, v: Option<&Value>, path: &str) -> Vec<IrImportItem> {
        let Some(Value::JArr(raw)) = v else {
            self.err("E1001", "import items must be an array", path);
            return Vec::new();
        };
        let mut items = Vec::new();
        for (i, it) in raw.iter().enumerate() {
            let ip = format!("{path}[{i}]");
            let Some(m) = field_map(it) else {
                self.err("E1001", "import item must be an object", ip);
                continue;
            };
            let Some(name) = get_field(m, "name").and_then(as_non_empty_str) else {
                self.err(
                    "E1001",
                    "import item name must be non-empty string",
                    format!("{ip}.name"),
                );
                continue;
            };
            let alias = match get_field(m, "as") {
                None | Some(Value::Null) => None,
                Some(av) => match as_non_empty_str(av) {
                    Some(s) => Some(s.to_string()),
                    None => {
                        self.err(
                            "E1001",
                            "import alias must be non-empty string",
                            format!("{ip}.as"),
                        );
                        continue;
                    }
                },
            };
            items.push(IrImportItem {
                name: name.to_string(),
                alias,
            });
        }
        items
    }

    pub(crate) fn read_decl(&mut self, v: &Value, path: &str) -> Option<IrDecl> {
        let Some(m) = field_map(v) else {
            self.err("E1001", "declaration must be an object", path);
            return None;
        };
        let kind = get_field(m, "d").and_then(|x| match x {
            Value::Str(s) => Some(&**s),
            _ => None,
        });
        let body = match kind {
            Some("type") => {
                let name = get_field(m, "name").and_then(as_non_empty_str);
                if name.is_none() {
                    self.err(
                        "E1001",
                        "type name must be non-empty string",
                        format!("{path}.name"),
                    );
                }
                let mut params = Vec::new();
                if let Some(rp) = get_field(m, "params") {
                    if let Value::JArr(raw_params) = rp {
                        for (i, p) in raw_params.iter().enumerate() {
                            let pp = format!("{path}.params[{i}]");
                            let Some(pm) = field_map(p) else {
                                self.err("E1001", "type param must be an object", pp);
                                continue;
                            };
                            let pn = get_field(pm, "name").and_then(as_non_empty_str);
                            if pn.is_none() {
                                self.err(
                                    "E1001",
                                    "type param name must be non-empty",
                                    format!("{pp}.name"),
                                );
                            }
                            let pt = get_field(pm, "type")
                                .and_then(|t| self.read_type(t, &format!("{pp}.type")));
                            if let Some(pns) = pn {
                                params.push(IrTypeParam {
                                    name: pns.to_string(),
                                    ty: pt,
                                });
                            }
                        }
                    } else {
                        self.err(
                            "E1001",
                            "type params must be an array",
                            format!("{path}.params"),
                        );
                    }
                }
                let ty =
                    get_field(m, "type").and_then(|t| self.read_type(t, &format!("{path}.type")));
                let tail =
                    get_field(m, "tail").and_then(|t| self.read_tail(t, &format!("{path}.tail")));
                match (name, ty) {
                    (Some(n), Some(t)) => Some(IrDeclBody::Type {
                        name: n.to_string(),
                        params,
                        ty: t,
                        tail,
                    }),
                    _ => None,
                }
            }
            Some("const") => {
                let name = get_field(m, "name").and_then(as_non_empty_str);
                if name.is_none() {
                    self.err(
                        "E1001",
                        "const name must be non-empty string",
                        format!("{path}.name"),
                    );
                }
                let ty =
                    get_field(m, "type").and_then(|t| self.read_type(t, &format!("{path}.type")));
                let expr =
                    get_field(m, "expr").and_then(|x| self.read_expr(x, &format!("{path}.expr")));
                match (name, expr) {
                    (Some(n), Some(ex)) => Some(IrDeclBody::Const {
                        name: n.to_string(),
                        ty,
                        expr: ex,
                    }),
                    _ => None,
                }
            }
            Some("func") => {
                let name = get_field(m, "name").and_then(as_non_empty_str);
                let raw_params = get_field(m, "params").and_then(|x| match x {
                    Value::JArr(a) => Some(a),
                    _ => None,
                });
                let (Some(name), Some(raw_params)) = (name, raw_params) else {
                    self.err("E1001", "func requires name and params array", path);
                    return None;
                };
                let mut params = Vec::new();
                for (i, p) in raw_params.iter().enumerate() {
                    let pp = format!("{path}.params[{i}]");
                    let Some(pm) = field_map(p) else {
                        self.err("E1001", "func param must be an object", pp);
                        continue;
                    };
                    let pn = get_field(pm, "name").and_then(as_non_empty_str);
                    let pt = get_field(pm, "type")
                        .and_then(|t| self.read_type(t, &format!("{pp}.type")));
                    if pn.is_none() {
                        self.err(
                            "E1001",
                            "func param name must be non-empty",
                            format!("{pp}.name"),
                        );
                    } else if let (Some(pns), Some(pty)) = (pn, pt) {
                        params.push(IrTypedParam {
                            name: pns.to_string(),
                            ty: pty,
                        });
                    }
                }
                let ret =
                    get_field(m, "ret").and_then(|r| self.read_type(r, &format!("{path}.ret")));
                let body =
                    get_field(m, "body").and_then(|b| self.read_expr(b, &format!("{path}.body")));
                body.map(|b| IrDeclBody::Func {
                    name: name.to_string(),
                    params,
                    ret,
                    body: b,
                })
            }
            Some("output") => {
                let name = get_field(m, "name").and_then(as_non_empty_str);
                if name.is_none() {
                    self.err(
                        "E1001",
                        "output name must be non-empty string",
                        format!("{path}.name"),
                    );
                }
                let ty =
                    get_field(m, "type").and_then(|t| self.read_type(t, &format!("{path}.type")));
                let expr =
                    get_field(m, "expr").and_then(|x| self.read_expr(x, &format!("{path}.expr")));
                match (name, ty, expr) {
                    (Some(n), Some(t), Some(ex)) => Some(IrDeclBody::Output {
                        name: n.to_string(),
                        ty: t,
                        expr: ex,
                    }),
                    _ => None,
                }
            }
            Some("input") => {
                let name = get_field(m, "name").and_then(as_non_empty_str);
                if name.is_none() {
                    self.err(
                        "E1001",
                        "input name must be non-empty string",
                        format!("{path}.name"),
                    );
                }
                let ty =
                    get_field(m, "type").and_then(|t| self.read_type(t, &format!("{path}.type")));
                let fallback = get_field(m, "fallback")
                    .and_then(|f| self.read_expr(f, &format!("{path}.fallback")));
                match (name, ty) {
                    (Some(n), Some(t)) => Some(IrDeclBody::Input {
                        name: n.to_string(),
                        ty: t,
                        fallback,
                    }),
                    _ => None,
                }
            }
            Some("diagnostic") => {
                let name = get_field(m, "name").and_then(as_non_empty_str);
                let raw_params = get_field(m, "params").and_then(|x| match x {
                    Value::JArr(a) => Some(a),
                    _ => None,
                });
                let sev = get_field(m, "severity").and_then(|x| match x {
                    Value::Str(s) => IrSeverity::parse_str(s),
                    _ => None,
                });
                let (Some(name), Some(raw_params), Some(severity)) = (name, raw_params, sev) else {
                    self.err("E1001", "invalid diagnostic declaration", path);
                    return None;
                };
                let mut params = Vec::new();
                for (i, p) in raw_params.iter().enumerate() {
                    let Some(pm) = field_map(p) else { continue };
                    let pn = get_field(pm, "name").and_then(as_non_empty_str);
                    let pt = get_field(pm, "type")
                        .and_then(|t| self.read_type(t, &format!("{path}.params[{i}].type")));
                    if let (Some(pns), Some(pty)) = (pn, pt) {
                        params.push(IrTypedParam {
                            name: pns.to_string(),
                            ty: pty,
                        });
                    }
                }
                let template =
                    self.read_template(get_field(m, "template"), &format!("{path}.template"));
                Some(IrDeclBody::Diagnostic {
                    name: name.to_string(),
                    params,
                    severity,
                    template,
                })
            }
            Some("dimension") => {
                let Some(name) = get_field(m, "name").and_then(as_non_empty_str) else {
                    self.err(
                        "E1001",
                        "dimension name must be non-empty",
                        format!("{path}.name"),
                    );
                    return None;
                };
                let terms = if let Some(rt) = get_field(m, "terms") {
                    if let Value::JArr(raw_terms) = rt {
                        let mut out_t = Vec::new();
                        for (i, term) in raw_terms.iter().enumerate() {
                            let Some(tm) = field_map(term) else { continue };
                            let tn = get_field(tm, "name").and_then(as_non_empty_str);
                            let exp = get_field(tm, "exp").and_then(as_i32);
                            match (tn, exp) {
                                (Some(n), Some(e)) => out_t.push(IrDimTerm {
                                    name: n.to_string(),
                                    exp: e,
                                }),
                                _ => self.err(
                                    "E1001",
                                    "dimension term requires name and integer exp",
                                    format!("{path}.terms[{i}]"),
                                ),
                            }
                        }
                        Some(out_t)
                    } else {
                        self.err(
                            "E1001",
                            "dimension terms must be an array",
                            format!("{path}.terms"),
                        );
                        None
                    }
                } else {
                    None
                };
                Some(IrDeclBody::Dimension {
                    name: name.to_string(),
                    terms,
                })
            }
            Some("unit") => {
                let Some(name) = get_field(m, "name").and_then(as_non_empty_str) else {
                    self.err(
                        "E1001",
                        "unit name must be non-empty",
                        format!("{path}.name"),
                    );
                    return None;
                };
                let dim = match get_field(m, "dim") {
                    None => None,
                    Some(dv) => match as_non_empty_str(dv) {
                        Some(s) => Some(s.to_string()),
                        None => {
                            self.err(
                                "E1001",
                                "unit dim must be non-empty string",
                                format!("{path}.dim"),
                            );
                            None
                        }
                    },
                };
                let base = match get_field(m, "base") {
                    None => None,
                    Some(bv) => match as_non_empty_str(bv) {
                        Some(s) => Some(s.to_string()),
                        None => {
                            self.err(
                                "E1001",
                                "unit base must be non-empty string",
                                format!("{path}.base"),
                            );
                            None
                        }
                    },
                };
                let factor = get_field(m, "factor")
                    .and_then(|f| self.read_expr(f, &format!("{path}.factor")));
                Some(IrDeclBody::Unit {
                    name: name.to_string(),
                    dim,
                    factor,
                    base,
                })
            }
            Some("import") => {
                let Some(from) = get_field(m, "from").and_then(as_non_empty_str) else {
                    self.err(
                        "E1001",
                        "import from must be non-empty string",
                        format!("{path}.from"),
                    );
                    return None;
                };
                let ns = match get_field(m, "ns") {
                    None => None,
                    Some(nv) => match as_non_empty_str(nv) {
                        Some(s) => Some(s.to_string()),
                        None => {
                            self.err(
                                "E1001",
                                "import ns must be non-empty string",
                                format!("{path}.ns"),
                            );
                            None
                        }
                    },
                };
                let names = get_field(m, "names")
                    .map(|nv| self.read_import_items(Some(nv), &format!("{path}.names")));
                if get_field(m, "ns").is_none() && names.is_none() {
                    self.err("E1001", "import requires names or ns", path);
                }
                Some(IrDeclBody::Import {
                    from: from.to_string(),
                    names,
                    ns,
                })
            }
            Some("re_export") => {
                let Some(from) = get_field(m, "from").and_then(as_non_empty_str) else {
                    self.err(
                        "E1001",
                        "re_export from must be non-empty string",
                        format!("{path}.from"),
                    );
                    return None;
                };
                let names = self.read_import_items(get_field(m, "names"), &format!("{path}.names"));
                Some(IrDeclBody::ReExport {
                    from: from.to_string(),
                    names,
                })
            }
            _ => {
                self.err(
                    "E1001",
                    format!("unknown declaration kind: {}", kind.unwrap_or("undefined")),
                    format!("{path}.d"),
                );
                return None;
            }
        };
        let body = body?;
        let exported = match get_field(m, "exported") {
            None => false,
            Some(Value::Bool(b)) => *b,
            _ => {
                self.err(
                    "E1001",
                    "exported must be boolean",
                    format!("{path}.exported"),
                );
                false
            }
        };
        let annotations = get_field(m, "annotations")
            .map(|a| self.read_anns(a, &format!("{path}.annotations")))
            .unwrap_or_default();
        let origin =
            get_field(m, "origin").and_then(|o| self.read_origin(o, &format!("{path}.origin")));
        Some(IrDecl {
            body,
            exported,
            annotations,
            origin,
        })
    }

    pub(crate) fn read_envelope(&mut self, v: &Value) -> Option<IrEnvelope> {
        let Some(m) = field_map(v) else {
            self.err("E1001", "IR root must be an object", "$");
            return None;
        };
        match get_field(m, "ir_version") {
            Some(Value::Str(ver)) if &**ver == IR_VERSION => {}
            Some(Value::Str(ver)) => {
                self.err(
                    "E1002",
                    format!("unsupported IR version \"{ver}\" (expected \"{IR_VERSION}\")"),
                    "$.ir_version",
                );
            }
            _ => self.err("E1001", "missing ir_version string", "$.ir_version"),
        }
        let entry = get_field(m, "entry").and_then(as_non_empty_str);
        if entry.is_none() {
            self.err("E1001", "entry must be a non-empty string", "$.entry");
        }
        let raw_mods = get_field(m, "modules").and_then(|x| match x {
            Value::JArr(a) => Some(a),
            _ => None,
        });
        if raw_mods.map(|a| a.is_empty()).unwrap_or(true) {
            self.err("E1001", "modules must be a non-empty array", "$.modules");
        }
        let mut extensions = Vec::new();
        if let Some(raw_exts) = get_field(m, "extensions") {
            match raw_exts {
                Value::JArr(items) => {
                    for (i, item) in items.iter().enumerate() {
                        match as_non_empty_str(item) {
                            Some(s) => extensions.push(s.to_string()),
                            None => self.err(
                                "E1001",
                                "extension identifier must be non-empty string",
                                format!("$.extensions[{i}]"),
                            ),
                        }
                    }
                }
                _ => self.err("E1001", "extensions must be an array", "$.extensions"),
            }
        }
        let mut modules = Vec::new();
        let mut ids = HashSet::new();
        if let Some(raw_mods) = raw_mods {
            for (i, rm) in raw_mods.iter().enumerate() {
                let mp = format!("$.modules[{i}]");
                let Some(mm) = field_map(rm) else {
                    self.err("E1001", "module must be an object", mp);
                    continue;
                };
                let Some(id) = get_field(mm, "id").and_then(as_non_empty_str) else {
                    self.err(
                        "E1001",
                        "module id must be non-empty string",
                        format!("{mp}.id"),
                    );
                    continue;
                };
                if !ids.insert(id.to_string()) {
                    self.err(
                        "E1001",
                        format!("duplicate module id \"{id}\""),
                        format!("{mp}.id"),
                    );
                    continue;
                }
                let Some(Value::JArr(raw_decls)) = get_field(mm, "declarations") else {
                    self.err(
                        "E1001",
                        "module declarations must be an array",
                        format!("{mp}.declarations"),
                    );
                    continue;
                };
                let mut declarations = Vec::new();
                for (j, rd) in raw_decls.iter().enumerate() {
                    if let Some(decl) = self.read_decl(rd, &format!("{mp}.declarations[{j}]")) {
                        declarations.push(decl);
                    }
                }
                let origin = get_field(mm, "origin")
                    .and_then(|o| self.read_origin(o, &format!("{mp}.origin")));
                modules.push(IrModule {
                    id: id.to_string(),
                    declarations,
                    origin,
                });
            }
        }
        if let Some(e) = entry {
            if !modules.is_empty() && !ids.contains(e) {
                self.err(
                    "E1001",
                    format!("entry module \"{e}\" not found in modules"),
                    "$.entry",
                );
            }
        }
        for (i, mod_ir) in modules.iter().enumerate() {
            for (j, d) in mod_ir.declarations.iter().enumerate() {
                let from = match &d.body {
                    IrDeclBody::Import { from, .. } | IrDeclBody::ReExport { from, .. } => {
                        Some(from.as_str())
                    }
                    _ => None,
                };
                if let Some(target) = from {
                    if !ids.contains(target) {
                        self.err(
                            "E1001",
                            format!(
                                "module \"{}\" references unknown module \"{target}\"",
                                mod_ir.id
                            ),
                            format!("$.modules[{i}].declarations[{j}].from"),
                        );
                    }
                }
            }
        }
        if !self.diags.is_empty() {
            return None;
        }
        let e = entry?;
        Some(IrEnvelope {
            ir_version: IR_VERSION.to_string(),
            entry: e.to_string(),
            modules,
            extensions,
        })
    }
}

// ---------------- canonical single-line IR serialization ----------------

fn enc_origin(o: &IrOrigin) -> String {
    let mut parts = vec![format!("\"source\":{}", json_str(&o.source))];
    if let Some(v) = o.line {
        parts.push(format!("\"line\":{v}"));
    }
    if let Some(v) = o.col {
        parts.push(format!("\"col\":{v}"));
    }
    if let Some(v) = o.end_line {
        parts.push(format!("\"end_line\":{v}"));
    }
    if let Some(v) = o.end_col {
        parts.push(format!("\"end_col\":{v}"));
    }
    format!("{{{}}}", parts.join(","))
}

pub(crate) fn enc_scalar(s: &IrScalar) -> String {
    match s {
        IrScalar::Null => "{\"k\":\"null\"}".into(),
        IrScalar::Bool(b) => format!("{{\"k\":\"bool\",\"v\":{b}}}"),
        IrScalar::Int(v) => format!("{{\"k\":\"int\",\"v\":{}}}", json_str(v)),
        IrScalar::Float(v) => format!("{{\"k\":\"float\",\"v\":{}}}", json_str(v)),
        IrScalar::Str(v) => format!("{{\"k\":\"string\",\"v\":{}}}", json_str(v)),
    }
}

fn enc_bound(b: &IrBound) -> String {
    match b {
        IrBound::Const(n) => format!("{{\"k\":\"const\",\"name\":{}}}", json_str(n)),
        IrBound::Int(v) => format!("{{\"k\":\"int\",\"v\":{}}}", json_str(v)),
        IrBound::Float(v) => format!("{{\"k\":\"float\",\"v\":{}}}", json_str(v)),
    }
}

fn enc_template(parts: &[IrTemplatePart]) -> String {
    let items: Vec<String> = parts
        .iter()
        .map(|p| match p {
            IrTemplatePart::Text(v) => format!("{{\"k\":\"text\",\"v\":{}}}", json_str(v)),
            IrTemplatePart::Expr(ex) => format!("{{\"k\":\"expr\",\"expr\":{}}}", enc_expr(ex)),
        })
        .collect();
    format!("[{}]", items.join(","))
}

fn enc_tail(t: &IrElseTail) -> String {
    match t {
        IrElseTail::Inline { severity, template } => format!(
            "{{\"t\":\"inline\",\"severity\":{},\"template\":{}}}",
            json_str(severity.as_str()),
            enc_template(template)
        ),
        IrElseTail::Ref { name, args } => format!(
            "{{\"t\":\"ref\",\"name\":{},\"args\":[{}]}}",
            json_str(name),
            args.iter().map(enc_expr).collect::<Vec<_>>().join(",")
        ),
    }
}

fn enc_anns(anns: &[IrAnnotation]) -> String {
    let items: Vec<String> = anns
        .iter()
        .map(|a| {
            let mut p = vec![
                format!("\"name\":{}", json_str(&a.name)),
                format!(
                    "\"args\":[{}]",
                    a.args.iter().map(enc_expr).collect::<Vec<_>>().join(",")
                ),
            ];
            if let Some(orig) = &a.origin {
                p.push(format!("\"origin\":{}", enc_origin(orig)));
            }
            format!("{{{}}}", p.join(","))
        })
        .collect();
    format!("[{}]", items.join(","))
}

fn enc_clauses(cs: &[IrForClause]) -> String {
    let items: Vec<String> = cs
        .iter()
        .map(|c| {
            format!(
                "{{\"v\":{},\"iter\":{},\"filters\":[{}]}}",
                json_str(&c.v),
                enc_expr(&c.iter),
                c.filters.iter().map(enc_expr).collect::<Vec<_>>().join(",")
            )
        })
        .collect();
    format!("[{}]", items.join(","))
}

fn enc_expr(x: &IrExpr) -> String {
    match x {
        IrExpr::Lit(v) => format!("{{\"e\":\"lit\",\"value\":{}}}", enc_scalar(v)),
        IrExpr::Quantity { num, unit } => format!(
            "{{\"e\":\"quantity\",\"num\":{},\"unit\":{}}}",
            json_str(num),
            json_str(unit)
        ),
        IrExpr::Template(parts) => {
            format!("{{\"e\":\"template\",\"parts\":{}}}", enc_template(parts))
        }
        IrExpr::Name(n) => format!("{{\"e\":\"name\",\"name\":{}}}", json_str(n)),
        IrExpr::Ctx(n) => format!("{{\"e\":\"ctx\",\"name\":{}}}", json_str(n)),
        IrExpr::Referrers { ty, member } => format!(
            "{{\"e\":\"referrers\",\"type\":{},\"member\":{}}}",
            json_str(ty),
            json_str(member)
        ),
        IrExpr::Obj(entries) => {
            let items: Vec<String> = entries
                .iter()
                .map(|en| match en {
                    IrObjEntry::Spread(ex) => {
                        format!("{{\"kind\":\"spread\",\"expr\":{}}}", enc_expr(ex))
                    }
                    IrObjEntry::Kv { key, val } => format!(
                        "{{\"kind\":\"kv\",\"key\":{},\"val\":{}}}",
                        json_str(key),
                        enc_expr(val)
                    ),
                })
                .collect();
            format!("{{\"e\":\"obj\",\"entries\":[{}]}}", items.join(","))
        }
        IrExpr::Arr(items) => {
            let xs: Vec<String> = items
                .iter()
                .map(|it| {
                    format!(
                        "{{\"spread\":{},\"expr\":{}}}",
                        it.spread,
                        enc_expr(&it.expr)
                    )
                })
                .collect();
            format!("{{\"e\":\"arr\",\"items\":[{}]}}", xs.join(","))
        }
        IrExpr::Comp { head, clauses } => format!(
            "{{\"e\":\"comp\",\"head\":{},\"clauses\":{}}}",
            enc_expr(head),
            enc_clauses(clauses)
        ),
        IrExpr::MapComp { key, val, clauses } => format!(
            "{{\"e\":\"mapcomp\",\"key\":{},\"val\":{},\"clauses\":{}}}",
            enc_expr(key),
            enc_expr(val),
            enc_clauses(clauses)
        ),
        IrExpr::Bin { op, l, r } => format!(
            "{{\"e\":\"bin\",\"op\":{},\"l\":{},\"r\":{}}}",
            json_str(op),
            enc_expr(l),
            enc_expr(r)
        ),
        IrExpr::Un { op, x } => {
            format!(
                "{{\"e\":\"un\",\"op\":{},\"x\":{}}}",
                json_str(op),
                enc_expr(x)
            )
        }
        IrExpr::If { c, t, f } => format!(
            "{{\"e\":\"if\",\"c\":{},\"t\":{},\"f\":{}}}",
            enc_expr(c),
            enc_expr(t),
            enc_expr(f)
        ),
        IrExpr::Lambda { params, body } => format!(
            "{{\"e\":\"lambda\",\"params\":[{}],\"body\":{}}}",
            params
                .iter()
                .map(|p| json_str(p))
                .collect::<Vec<_>>()
                .join(","),
            enc_expr(body)
        ),
        IrExpr::Call { fun, args } => format!(
            "{{\"e\":\"call\",\"fn\":{},\"args\":[{}]}}",
            enc_expr(fun),
            args.iter().map(enc_expr).collect::<Vec<_>>().join(",")
        ),
        IrExpr::Member { x, name, safe } => {
            let mut p = vec![
                "\"e\":\"member\"".to_string(),
                format!("\"x\":{}", enc_expr(x)),
                format!("\"name\":{}", json_str(name)),
            ];
            if *safe {
                p.push("\"safe\":true".into());
            }
            format!("{{{}}}", p.join(","))
        }
        IrExpr::Index { x, i } => {
            format!(
                "{{\"e\":\"index\",\"x\":{},\"i\":{}}}",
                enc_expr(x),
                enc_expr(i)
            )
        }
        IrExpr::With { base, patch } => format!(
            "{{\"e\":\"with\",\"base\":{},\"patch\":{}}}",
            enc_expr(base),
            enc_expr(patch)
        ),
        IrExpr::Pattern(re) => format!("{{\"e\":\"pattern\",\"re\":{}}}", json_str(re)),
        IrExpr::Match { subject, arms } => {
            let items: Vec<String> = arms
                .iter()
                .map(|a| {
                    let mut p = vec![format!("\"v\":{}", json_str(&a.v))];
                    if let Some(ty) = &a.ty {
                        p.push(format!("\"type\":{}", enc_type(ty)));
                    }
                    p.push(format!("\"body\":{}", enc_expr(&a.body)));
                    format!("{{{}}}", p.join(","))
                })
                .collect();
            format!(
                "{{\"e\":\"match\",\"subject\":{},\"arms\":[{}]}}",
                enc_expr(subject),
                items.join(",")
            )
        }
    }
}

fn enc_member(m: &IrMember) -> String {
    let mut p = Vec::new();
    match &m.body {
        IrMemberBody::Required { name, ty } => {
            p.push("\"m\":\"required\"".into());
            p.push(format!("\"name\":{}", json_str(name)));
            p.push(format!("\"type\":{}", enc_type(ty)));
        }
        IrMemberBody::Optional { name, ty } => {
            p.push("\"m\":\"optional\"".into());
            p.push(format!("\"name\":{}", json_str(name)));
            p.push(format!("\"type\":{}", enc_type(ty)));
        }
        IrMemberBody::Defaulted { name, ty, expr } => {
            p.push("\"m\":\"defaulted\"".into());
            p.push(format!("\"name\":{}", json_str(name)));
            p.push(format!("\"type\":{}", enc_type(ty)));
            p.push(format!("\"expr\":{}", enc_expr(expr)));
        }
        IrMemberBody::Derived { name, ty, expr } => {
            p.push("\"m\":\"derived\"".into());
            p.push(format!("\"name\":{}", json_str(name)));
            if let Some(t) = ty {
                p.push(format!("\"type\":{}", enc_type(t)));
            }
            p.push(format!("\"expr\":{}", enc_expr(expr)));
        }
        IrMemberBody::Hidden { name, ty, expr } => {
            p.push("\"m\":\"hidden\"".into());
            p.push(format!("\"name\":{}", json_str(name)));
            if let Some(t) = ty {
                p.push(format!("\"type\":{}", enc_type(t)));
            }
            p.push(format!("\"expr\":{}", enc_expr(expr)));
        }
        IrMemberBody::Context { variable, ty } => {
            p.push("\"m\":\"context\"".into());
            p.push(format!("\"variable\":{}", json_str(variable)));
            p.push(format!("\"type\":{}", enc_type(ty)));
        }
        IrMemberBody::Assert { name, cond, tail } => {
            p.push("\"m\":\"assert\"".into());
            p.push(format!("\"name\":{}", json_str(name)));
            p.push(format!("\"cond\":{}", enc_expr(cond)));
            if let Some(tl) = tail {
                p.push(format!("\"tail\":{}", enc_tail(tl)));
            }
        }
        IrMemberBody::When { cond, body } => {
            p.push("\"m\":\"when\"".into());
            p.push(format!("\"cond\":{}", enc_expr(cond)));
            p.push(format!(
                "\"body\":[{}]",
                body.iter().map(enc_member).collect::<Vec<_>>().join(",")
            ));
        }
    }
    if !m.annotations.is_empty() {
        p.push(format!("\"annotations\":{}", enc_anns(&m.annotations)));
    }
    if let Some(orig) = &m.origin {
        p.push(format!("\"origin\":{}", enc_origin(orig)));
    }
    format!("{{{}}}", p.join(","))
}

fn enc_type(t: &IrType) -> String {
    match t {
        IrType::Prim(name) => format!("{{\"k\":\"prim\",\"name\":{}}}", json_str(name)),
        IrType::Lit(value) => format!("{{\"k\":\"lit\",\"value\":{}}}", enc_scalar(value)),
        IrType::Range { lo, hi, excl } => format!(
            "{{\"k\":\"range\",\"lo\":{},\"hi\":{},\"excl\":{excl}}}",
            enc_bound(lo),
            enc_bound(hi)
        ),
        IrType::Pattern(re) => format!("{{\"k\":\"pattern\",\"re\":{}}}", json_str(re)),
        IrType::Record { members, open } => format!(
            "{{\"k\":\"record\",\"members\":[{}],\"open\":{open}}}",
            members.iter().map(enc_member).collect::<Vec<_>>().join(",")
        ),
        IrType::Map { key, val } => format!(
            "{{\"k\":\"map\",\"key\":{},\"val\":{}}}",
            enc_type(key),
            enc_type(val)
        ),
        IrType::Array { elem, lo, hi, excl } => {
            let mut p = vec![
                "\"k\":\"array\"".to_string(),
                format!("\"elem\":{}", enc_type(elem)),
            ];
            if let Some(l) = lo {
                p.push(format!("\"lo\":{}", enc_bound(l)));
            }
            if let Some(h) = hi {
                p.push(format!("\"hi\":{}", enc_bound(h)));
            }
            if *excl {
                p.push("\"excl\":true".into());
            }
            format!("{{{}}}", p.join(","))
        }
        IrType::Union(arms) => format!(
            "{{\"k\":\"union\",\"arms\":[{}]}}",
            arms.iter().map(enc_type).collect::<Vec<_>>().join(",")
        ),
        IrType::Isect(arms) => format!(
            "{{\"k\":\"isect\",\"arms\":[{}]}}",
            arms.iter().map(enc_type).collect::<Vec<_>>().join(",")
        ),
        IrType::Func { params, ret } => format!(
            "{{\"k\":\"func\",\"params\":[{}],\"ret\":{}}}",
            params.iter().map(enc_type).collect::<Vec<_>>().join(","),
            enc_type(ret)
        ),
        IrType::Named {
            name,
            args,
            preds,
            ext,
        } => {
            let mut p = vec![
                "\"k\":\"named\"".to_string(),
                format!("\"name\":{}", json_str(name)),
                format!(
                    "\"args\":[{}]",
                    args.iter().map(enc_type).collect::<Vec<_>>().join(",")
                ),
            ];
            if !preds.is_empty() {
                p.push(format!(
                    "\"preds\":[{}]",
                    preds.iter().map(enc_expr).collect::<Vec<_>>().join(",")
                ));
            }
            if let Some(ex) = ext {
                p.push(format!("\"ext\":{}", enc_type(ex)));
            }
            format!("{{{}}}", p.join(","))
        }
    }
}

fn enc_import_items(items: &[IrImportItem]) -> String {
    let xs: Vec<String> = items
        .iter()
        .map(|it| match &it.alias {
            Some(a) => format!("{{\"name\":{},\"as\":{}}}", json_str(&it.name), json_str(a)),
            None => format!("{{\"name\":{}}}", json_str(&it.name)),
        })
        .collect();
    format!("[{}]", xs.join(","))
}

pub(crate) fn enc_decl(d: &IrDecl) -> String {
    let mut p = Vec::new();
    match &d.body {
        IrDeclBody::Type {
            name,
            params,
            ty,
            tail,
        } => {
            p.push("\"d\":\"type\"".into());
            p.push(format!("\"name\":{}", json_str(name)));
            if !params.is_empty() {
                let ps: Vec<String> = params
                    .iter()
                    .map(|tp| match &tp.ty {
                        Some(t) => format!(
                            "{{\"name\":{},\"type\":{}}}",
                            json_str(&tp.name),
                            enc_type(t)
                        ),
                        None => format!("{{\"name\":{}}}", json_str(&tp.name)),
                    })
                    .collect();
                p.push(format!("\"params\":[{}]", ps.join(",")));
            }
            p.push(format!("\"type\":{}", enc_type(ty)));
            if let Some(tl) = tail {
                p.push(format!("\"tail\":{}", enc_tail(tl)));
            }
        }
        IrDeclBody::Const { name, ty, expr } => {
            p.push("\"d\":\"const\"".into());
            p.push(format!("\"name\":{}", json_str(name)));
            if let Some(t) = ty {
                p.push(format!("\"type\":{}", enc_type(t)));
            }
            p.push(format!("\"expr\":{}", enc_expr(expr)));
        }
        IrDeclBody::Func {
            name,
            params,
            ret,
            body,
        } => {
            p.push("\"d\":\"func\"".into());
            p.push(format!("\"name\":{}", json_str(name)));
            let ps: Vec<String> = params
                .iter()
                .map(|fp| {
                    format!(
                        "{{\"name\":{},\"type\":{}}}",
                        json_str(&fp.name),
                        enc_type(&fp.ty)
                    )
                })
                .collect();
            p.push(format!("\"params\":[{}]", ps.join(",")));
            if let Some(r) = ret {
                p.push(format!("\"ret\":{}", enc_type(r)));
            }
            p.push(format!("\"body\":{}", enc_expr(body)));
        }
        IrDeclBody::Output { name, ty, expr } => {
            p.push("\"d\":\"output\"".into());
            p.push(format!("\"name\":{}", json_str(name)));
            p.push(format!("\"type\":{}", enc_type(ty)));
            p.push(format!("\"expr\":{}", enc_expr(expr)));
        }
        IrDeclBody::Input { name, ty, fallback } => {
            p.push("\"d\":\"input\"".into());
            p.push(format!("\"name\":{}", json_str(name)));
            p.push(format!("\"type\":{}", enc_type(ty)));
            if let Some(fb) = fallback {
                p.push(format!("\"fallback\":{}", enc_expr(fb)));
            }
        }
        IrDeclBody::Diagnostic {
            name,
            params,
            severity,
            template,
        } => {
            p.push("\"d\":\"diagnostic\"".into());
            p.push(format!("\"name\":{}", json_str(name)));
            let ps: Vec<String> = params
                .iter()
                .map(|dp| {
                    format!(
                        "{{\"name\":{},\"type\":{}}}",
                        json_str(&dp.name),
                        enc_type(&dp.ty)
                    )
                })
                .collect();
            p.push(format!("\"params\":[{}]", ps.join(",")));
            p.push(format!("\"severity\":{}", json_str(severity.as_str())));
            p.push(format!("\"template\":{}", enc_template(template)));
        }
        IrDeclBody::Dimension { name, terms } => {
            p.push("\"d\":\"dimension\"".into());
            p.push(format!("\"name\":{}", json_str(name)));
            if let Some(ts) = terms {
                let txs: Vec<String> = ts
                    .iter()
                    .map(|tm| format!("{{\"name\":{},\"exp\":{}}}", json_str(&tm.name), tm.exp))
                    .collect();
                p.push(format!("\"terms\":[{}]", txs.join(",")));
            }
        }
        IrDeclBody::Unit {
            name,
            dim,
            factor,
            base,
        } => {
            p.push("\"d\":\"unit\"".into());
            p.push(format!("\"name\":{}", json_str(name)));
            if let Some(dm) = dim {
                p.push(format!("\"dim\":{}", json_str(dm)));
            }
            if let Some(fc) = factor {
                p.push(format!("\"factor\":{}", enc_expr(fc)));
            }
            if let Some(bs) = base {
                p.push(format!("\"base\":{}", json_str(bs)));
            }
        }
        IrDeclBody::Import { from, names, ns } => {
            p.push("\"d\":\"import\"".into());
            p.push(format!("\"from\":{}", json_str(from)));
            if let Some(ns_items) = names {
                p.push(format!("\"names\":{}", enc_import_items(ns_items)));
            }
            if let Some(ns_name) = ns {
                p.push(format!("\"ns\":{}", json_str(ns_name)));
            }
        }
        IrDeclBody::ReExport { from, names } => {
            p.push("\"d\":\"re_export\"".into());
            p.push(format!("\"from\":{}", json_str(from)));
            p.push(format!("\"names\":{}", enc_import_items(names)));
        }
    }
    if d.exported {
        p.push("\"exported\":true".into());
    }
    if !d.annotations.is_empty() {
        p.push(format!("\"annotations\":{}", enc_anns(&d.annotations)));
    }
    if let Some(orig) = &d.origin {
        p.push(format!("\"origin\":{}", enc_origin(orig)));
    }
    format!("{{{}}}", p.join(","))
}

pub(crate) fn enc_envelope_raw(envelope: &IrEnvelope) -> String {
    let mods: Vec<String> = envelope
        .modules
        .iter()
        .map(|m| {
            let mut mp = vec![
                format!("\"id\":{}", json_str(&m.id)),
                format!(
                    "\"declarations\":[{}]",
                    m.declarations
                        .iter()
                        .map(enc_decl)
                        .collect::<Vec<_>>()
                        .join(",")
                ),
            ];
            if let Some(orig) = &m.origin {
                mp.push(format!("\"origin\":{}", enc_origin(orig)));
            }
            format!("{{{}}}", mp.join(","))
        })
        .collect();
    let exts = format!(
        "[{}]",
        envelope
            .extensions
            .iter()
            .map(|x| json_str(x))
            .collect::<Vec<_>>()
            .join(",")
    );
    format!(
        "{{\"ir_version\":{},\"entry\":{},\"modules\":[{}],\"extensions\":{exts}}}",
        json_str(&envelope.ir_version),
        json_str(&envelope.entry),
        mods.join(",")
    )
}

/// Validate an in-memory [`IrEnvelope`], returning structural/version diagnostics (`E1001`/`E1002`).
pub fn validate_ir_envelope(envelope: &IrEnvelope, file: &str) -> Vec<CoreDiagnostic> {
    let json = enc_envelope_raw(envelope);
    match read_json(&json) {
        Ok(raw) => {
            let mut dec = IrDecoder::new(file);
            dec.read_envelope(&raw);
            dec.diags
        }
        Err(err) => vec![make_core_diagnostic(
            file,
            IrSeverity::Error,
            format!("invalid IR envelope: {}", fail_msg(err)),
            "$",
            Some("E1001"),
            None,
            None,
        )],
    }
}

/// Parse and validate `decl-ir/v1` wire JSON losslessly, failing closed on invalid input.
pub fn parse_ir(json_text: &str, file: &str) -> IrParseResult {
    if let Err(err) = validate_json_rfc8259(json_text) {
        return IrParseResult {
            ok: false,
            envelope: None,
            diagnostics: vec![make_core_diagnostic(
                file,
                IrSeverity::Error,
                format!("invalid IR JSON: {err}"),
                "$",
                Some("E1001"),
                None,
                None,
            )],
        };
    }
    let raw = match read_json(json_text) {
        Ok(v) => v,
        Err(err) => {
            return IrParseResult {
                ok: false,
                envelope: None,
                diagnostics: vec![make_core_diagnostic(
                    file,
                    IrSeverity::Error,
                    format!("invalid IR JSON: {}", fail_msg(err)),
                    "$",
                    Some("E1001"),
                    None,
                    None,
                )],
            };
        }
    };
    let mut dec = IrDecoder::new(file);
    let envelope = dec.read_envelope(&raw);
    if !dec.diags.is_empty() {
        return IrParseResult {
            ok: false,
            envelope: None,
            diagnostics: dec.diags,
        };
    }
    match envelope {
        Some(env) => IrParseResult {
            ok: true,
            envelope: Some(env),
            diagnostics: Vec::new(),
        },
        None => IrParseResult {
            ok: false,
            envelope: None,
            diagnostics: vec![make_core_diagnostic(
                file,
                IrSeverity::Error,
                "invalid IR envelope",
                "$",
                Some("E1001"),
                None,
                None,
            )],
        },
    }
}

/// Validate and serialize `envelope` into canonical single-line `decl-ir/v1` UTF-8 JSON.
pub fn serialize_ir(envelope: &IrEnvelope) -> Result<String, String> {
    let diags = validate_ir_envelope(envelope, "<ir>");
    if let Some(first) = diags.first() {
        return Err(first.message.clone());
    }
    Ok(enc_envelope_raw(envelope))
}

pub(crate) fn ir_expr_to_json(expr: &IrExpr) -> String {
    enc_expr(expr)
}

pub(crate) fn ir_type_to_json(ty: &IrType) -> String {
    enc_type(ty)
}

pub(crate) fn ir_member_to_json(mem: &IrMember) -> String {
    enc_member(mem)
}

pub(crate) fn ir_tail_to_json(tail: &IrElseTail) -> String {
    enc_tail(tail)
}

pub(crate) fn ir_anns_to_json(anns: &[IrAnnotation]) -> String {
    enc_anns(anns)
}

pub(crate) fn ir_decl_to_json(decl: &IrDecl) -> String {
    enc_decl(decl)
}

pub(crate) fn ir_module_to_json(m: &IrModule) -> String {
    let ds: Vec<String> = m.declarations.iter().map(enc_decl).collect();
    let mut parts = vec![
        format!("\"id\":{}", json_str(&m.id)),
        format!("\"declarations\":[{}]", ds.join(",")),
    ];
    if let Some(orig) = &m.origin {
        parts.push(format!("\"origin\":{}", enc_origin(orig)));
    }
    format!("{{{}}}", parts.join(","))
}

pub(crate) fn ir_json_to_expr(json_text: &str, file: &str) -> Result<IrExpr, String> {
    validate_json_rfc8259(json_text)?;
    let raw = read_json(json_text).map_err(fail_msg)?;
    let mut dec = IrDecoder::new(file);
    let out = dec.read_expr(&raw, "$");
    if let Some(first) = dec.diags.first() {
        return Err(first.message.clone());
    }
    out.ok_or_else(|| "invalid IR expression".to_string())
}

pub(crate) fn ir_json_to_type(json_text: &str, file: &str) -> Result<IrType, String> {
    validate_json_rfc8259(json_text)?;
    let raw = read_json(json_text).map_err(fail_msg)?;
    let mut dec = IrDecoder::new(file);
    let out = dec.read_type(&raw, "$");
    if let Some(first) = dec.diags.first() {
        return Err(first.message.clone());
    }
    out.ok_or_else(|| "invalid IR type".to_string())
}

pub(crate) fn ir_json_to_member(json_text: &str, file: &str) -> Result<IrMember, String> {
    validate_json_rfc8259(json_text)?;
    let raw = read_json(json_text).map_err(fail_msg)?;
    let mut dec = IrDecoder::new(file);
    let out = dec.read_member(&raw, "$");
    if let Some(first) = dec.diags.first() {
        return Err(first.message.clone());
    }
    out.ok_or_else(|| "invalid IR member".to_string())
}

pub(crate) fn ir_json_to_tail(json_text: &str, file: &str) -> Result<IrElseTail, String> {
    validate_json_rfc8259(json_text)?;
    let raw = read_json(json_text).map_err(fail_msg)?;
    let mut dec = IrDecoder::new(file);
    let out = dec.read_tail(&raw, "$");
    if let Some(first) = dec.diags.first() {
        return Err(first.message.clone());
    }
    out.ok_or_else(|| "invalid IR tail".to_string())
}

pub(crate) fn ir_json_to_anns(json_text: &str, file: &str) -> Result<Vec<IrAnnotation>, String> {
    validate_json_rfc8259(json_text)?;
    let raw = read_json(json_text).map_err(fail_msg)?;
    let mut dec = IrDecoder::new(file);
    let out = dec.read_anns(&raw, "$");
    if let Some(first) = dec.diags.first() {
        return Err(first.message.clone());
    }
    Ok(out)
}

pub(crate) fn ir_json_to_decl(json_text: &str, file: &str) -> Result<IrDecl, String> {
    validate_json_rfc8259(json_text)?;
    let raw = read_json(json_text).map_err(fail_msg)?;
    let mut dec = IrDecoder::new(file);
    let out = dec.read_decl(&raw, "$");
    if let Some(first) = dec.diags.first() {
        return Err(first.message.clone());
    }
    out.ok_or_else(|| "invalid IR declaration".to_string())
}

pub(crate) fn ir_json_to_module(json_text: &str, file: &str) -> Result<IrModule, String> {
    validate_json_rfc8259(json_text)?;
    let raw = read_json(json_text).map_err(fail_msg)?;
    let Some(mm) = field_map(&raw) else {
        return Err("IR module must be an object".to_string());
    };
    let Some(id) = get_field(mm, "id").and_then(as_non_empty_str) else {
        return Err("module id must be non-empty string".to_string());
    };
    let Some(Value::JArr(raw_decls)) = get_field(mm, "declarations") else {
        return Err("module declarations must be an array".to_string());
    };
    let mut dec = IrDecoder::new(file);
    let mut declarations = Vec::new();
    for (j, rd) in raw_decls.iter().enumerate() {
        if let Some(d) = dec.read_decl(rd, &format!("$.declarations[{j}]")) {
            declarations.push(d);
        }
    }
    let origin = get_field(mm, "origin").and_then(|o| dec.read_origin(o, "$.origin"));
    if let Some(first) = dec.diags.first() {
        return Err(first.message.clone());
    }
    Ok(IrModule {
        id: id.to_string(),
        declarations,
        origin,
    })
}

// ---------------- frontend bridges (.decl -> IrEnvelope) ----------------

/// Parse `.decl` source text, run surface checks (`E4052`), and lower into a single-module [`IrEnvelope`].
pub fn source_to_ir(source: &str, module_id: &str) -> IrParseResult {
    let pr = parse_source(source);
    if !pr.errors.is_empty() {
        let (row, col) = pr.errors[0];
        return IrParseResult {
            ok: false,
            envelope: None,
            diagnostics: vec![make_core_diagnostic(
                module_id,
                IrSeverity::Error,
                format!("{module_id}: {} parse error(s)", pr.errors.len()),
                "",
                Some("E2001"),
                None,
                Some(IrLocation {
                    file: module_id.to_string(),
                    line: row + 1,
                    col: col + 1,
                }),
            )],
        };
    }
    let surf = sort_diags(check_surface(&pr.decls));
    if !surf.is_empty() {
        return IrParseResult {
            ok: false,
            envelope: None,
            diagnostics: surf
                .iter()
                .map(|d| diag_to_core_diagnostic(module_id, d))
                .collect(),
        };
    }
    let mod_ir = ast_to_ir_module(module_id, &pr.decls, Some(module_id), None);
    IrParseResult {
        ok: true,
        envelope: Some(IrEnvelope {
            ir_version: IR_VERSION.to_string(),
            entry: module_id.to_string(),
            modules: vec![mod_ir],
            extensions: Vec::new(),
        }),
        diagnostics: Vec::new(),
    }
}

fn normalize_path(p: &Path) -> PathBuf {
    let mut parts: Vec<Component<'_>> = Vec::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(parts.last(), Some(Component::Normal(_))) {
                    parts.pop();
                } else if !matches!(
                    parts.last(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    parts.push(c);
                }
            }
            _ => parts.push(c),
        }
    }
    parts.iter().collect()
}

fn relative_posix(base: &Path, target: &Path) -> String {
    let base_comps: Vec<Component<'_>> = base.components().collect();
    let target_comps: Vec<Component<'_>> = target.components().collect();
    let mut common = 0usize;
    while common < base_comps.len()
        && common < target_comps.len()
        && base_comps[common] == target_comps[common]
    {
        common += 1;
    }
    let mut segs: Vec<String> = Vec::new();
    for c in &base_comps[common..] {
        if matches!(c, Component::Normal(_)) {
            segs.push("..".to_string());
        }
    }
    for c in &target_comps[common..] {
        if let Component::Normal(s) = c {
            segs.push(s.to_string_lossy().replace('\\', "/"));
        }
    }
    let rel = segs.join("/");
    if rel.is_empty() || rel == "." {
        target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".".to_string())
    } else {
        rel
    }
}

/// Load a file-backed `.decl` entry module and its imports/packages into a self-contained multi-module [`IrEnvelope`].
pub fn universe_to_ir(entry_path: &str) -> IrParseResult {
    let entry_abs = normalize_path(
        &std::path::absolute(entry_path).unwrap_or_else(|_| PathBuf::from(entry_path)),
    );
    let pkg = open_package_universe(&entry_abs);
    let mut pre: Vec<Diag> = Vec::new();
    if let Some(u) = &pkg {
        pre.extend(u.diags.clone());
        pre.extend(verify_lock(u));
    }
    if pre.iter().any(|d| d.severity == "error") {
        let diags = sort_diags(pre)
            .iter()
            .map(|d| diag_to_core_diagnostic(entry_path, d))
            .collect();
        return IrParseResult {
            ok: false,
            envelope: None,
            diagnostics: diags,
        };
    }
    let loaded = load_modules(&entry_abs, pkg.as_ref().map(|u| &u.resolver), None);
    let Some(entry_mod) = loaded.entry.as_ref() else {
        return IrParseResult {
            ok: false,
            envelope: None,
            diagnostics: sort_diags(loaded.diags)
                .iter()
                .map(|d| diag_to_core_diagnostic(entry_path, d))
                .collect(),
        };
    };
    if !loaded.diags.is_empty() {
        return IrParseResult {
            ok: false,
            envelope: None,
            diagnostics: sort_diags(loaded.diags)
                .iter()
                .map(|d| diag_to_core_diagnostic(entry_path, d))
                .collect(),
        };
    }
    let base_dir = pkg
        .as_ref()
        .map(|u| normalize_path(&u.root_dir))
        .unwrap_or_else(|| {
            entry_abs
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf()
        });
    let mut path_to_id: HashMap<PathBuf, String> = HashMap::new();
    let mut used_ids: HashSet<String> = HashSet::new();
    for m in &loaded.modules {
        let norm_m = normalize_path(&m.path);
        let mut rel = relative_posix(&base_dir, &norm_m);
        while used_ids.contains(&rel) {
            rel = format!("{rel}#{}", used_ids.len());
        }
        used_ids.insert(rel.clone());
        path_to_id.insert(norm_m, rel);
    }
    let mut surf_diags: Vec<CoreDiagnostic> = Vec::new();
    for m in &loaded.modules {
        let id = &path_to_id[&normalize_path(&m.path)];
        for d in check_surface(&m.decls) {
            surf_diags.push(diag_to_core_diagnostic(id, &d));
        }
    }
    if !surf_diags.is_empty() {
        return IrParseResult {
            ok: false,
            envelope: None,
            diagnostics: surf_diags,
        };
    }
    let mut ir_modules: Vec<IrModule> = Vec::new();
    for m in &loaded.modules {
        let norm_m = normalize_path(&m.path);
        let id = path_to_id[&norm_m].clone();
        let mut rewrites: HashMap<String, String> = HashMap::new();
        let from_dir = norm_m.parent().unwrap_or_else(|| Path::new("."));
        for d in &m.decls {
            let from = match &d.body {
                DeclBody::Import { from, .. } | DeclBody::ReExport { from, .. } => Some(from),
                _ => None,
            };
            let Some(spec) = from else { continue };
            let target = if spec.starts_with("./") || spec.starts_with("../") {
                Some(normalize_path(&from_dir.join(spec)))
            } else if let Some(u) = &pkg {
                (u.resolver)(spec, from_dir)
                    .ok()
                    .map(|p| normalize_path(&p))
            } else {
                None
            };
            if let Some(t) = target {
                if let Some(tid) = path_to_id.get(&t) {
                    rewrites.insert(spec.clone(), tid.clone());
                }
            }
        }
        ir_modules.push(ast_to_ir_module(&id, &m.decls, Some(&id), Some(&rewrites)));
    }
    let entry_id = path_to_id[&normalize_path(&entry_mod.path)].clone();
    IrParseResult {
        ok: true,
        envelope: Some(IrEnvelope {
            ir_version: IR_VERSION.to_string(),
            entry: entry_id,
            modules: ir_modules,
            extensions: Vec::new(),
        }),
        diagnostics: Vec::new(),
    }
}
