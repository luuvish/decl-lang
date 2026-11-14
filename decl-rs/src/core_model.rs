//! Stage 1 Semantic Core builder, compiler, validator, evaluator, and inspector
//! operating purely on `decl-ir/v1` without filesystem I/O or surface checks (`E4052`).

use crate::ast::Loc;
use crate::checker::check_semantic_module;
use crate::ir::{
    canonical_float, diag_to_core_diagnostic, fail_msg, ir_to_decls, make_core_diagnostic,
    validate_ir_envelope, validate_json_rfc8259, CoreDiagnostic, IrDecl, IrDeclBody, IrDimTerm,
    IrElseTail, IrEnvelope, IrExpr, IrMember, IrMemberBody, IrModule, IrObjEntry, IrOrigin,
    IrSeverity, IrTemplatePart, IrType, IrTypeParam, IrTypedParam, IR_VERSION,
};
use crate::module::{link_modules, run_universe, Bind, Module, ModuleUnit};
use crate::semantics::{json_str, read_json, sort_diags, Num, Value};
use indexmap::IndexMap;
use num_bigint::BigInt;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

// ---------------- lossless values and inputs ----------------

/// Tagged lossless runtime value across TypeScript, Rust, and Python (`6.0` vs `6`, arbitrary ints).
#[derive(Debug, Clone, PartialEq)]
pub enum CoreValue {
    /// JSON `null`.
    Null,
    /// JSON boolean.
    Bool(bool),
    /// Exact arbitrary-precision integer.
    Int(BigInt),
    /// Finite IEEE-754 float (normalized so `-0.0` becomes `0.0`).
    Float(f64),
    /// UTF-8 string.
    Str(String),
    /// Ordered sequence of values.
    Array(Vec<CoreValue>),
    /// Ordered object entries (`(key, value)` pairs).
    Object(Vec<(String, CoreValue)>),
}

/// Input binding source: canonical JSON text (via `read_json`) or lossless [`CoreValue`].
#[derive(Debug, Clone, PartialEq)]
pub enum CoreInput {
    /// Raw UTF-8 JSON document text.
    Json(String),
    /// Pre-decoded lossless value.
    Value(CoreValue),
}

/// Convenience constructors for lossless [`CoreValue`] values.
pub mod cv {
    use super::CoreValue;
    use num_bigint::BigInt;

    /// Null value.
    pub fn null() -> CoreValue {
        CoreValue::Null
    }
    /// Boolean value.
    pub fn bool(v: bool) -> CoreValue {
        CoreValue::Bool(v)
    }
    /// Arbitrary-precision integer value.
    pub fn int(v: impl Into<BigInt>) -> CoreValue {
        CoreValue::Int(v.into())
    }
    /// Finite float value (`-0.0` normalized to `0.0`).
    pub fn float(v: f64) -> Result<CoreValue, String> {
        if !v.is_finite() {
            return Err("non-finite CoreValue float".into());
        }
        Ok(CoreValue::Float(if v == 0.0 { 0.0 } else { v }))
    }
    /// String value.
    pub fn str(v: impl Into<String>) -> CoreValue {
        CoreValue::Str(v.into())
    }
    /// Array value.
    pub fn arr(items: Vec<CoreValue>) -> CoreValue {
        CoreValue::Array(items)
    }
    /// Object value preserving entry order.
    pub fn obj(entries: Vec<(String, CoreValue)>) -> CoreValue {
        CoreValue::Object(entries)
    }
}

/// Serialize a [`CoreValue`] directly into canonical single-line UTF-8 JSON.
pub fn core_value_to_json(val: &CoreValue) -> Result<String, String> {
    match val {
        CoreValue::Null => Ok("null".into()),
        CoreValue::Bool(b) => Ok(if *b { "true" } else { "false" }.into()),
        CoreValue::Int(i) => Ok(i.to_string()),
        CoreValue::Float(f) => canonical_float(*f),
        CoreValue::Str(s) => Ok(json_str(s)),
        CoreValue::Array(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for it in items {
                parts.push(core_value_to_json(it)?);
            }
            Ok(format!("[{}]", parts.join(",")))
        }
        CoreValue::Object(entries) => {
            let mut parts = Vec::with_capacity(entries.len());
            for (k, v) in entries {
                parts.push(format!("{}:{}", json_str(k), core_value_to_json(v)?));
            }
            Ok(format!("{{{}}}", parts.join(",")))
        }
    }
}

fn value_to_core_value(v: &Value) -> Result<CoreValue, String> {
    match v {
        Value::Null => Ok(CoreValue::Null),
        Value::Bool(b) => Ok(CoreValue::Bool(*b)),
        Value::Int(n) => Ok(CoreValue::Int(n.to_big())),
        Value::Float(f) => {
            if !f.is_finite() {
                return Err("non-finite JSON number".into());
            }
            Ok(CoreValue::Float(if *f == 0.0 { 0.0 } else { *f }))
        }
        Value::Str(s) => Ok(CoreValue::Str(s.to_string())),
        Value::JArr(items) => {
            let mut out = Vec::with_capacity(items.len());
            for it in items.iter() {
                out.push(value_to_core_value(it)?);
            }
            Ok(CoreValue::Array(out))
        }
        Value::JObj(entries) => {
            let mut out = Vec::with_capacity(entries.len());
            for (k, val) in entries.iter() {
                out.push((k.clone(), value_to_core_value(val)?));
            }
            Ok(CoreValue::Object(out))
        }
        other => Err(format!("unexpected raw value: {other:?}")),
    }
}

/// Decode JSON text losslessly into [`CoreValue`], preserving integer vs float distinction and key order.
pub fn json_to_core_value(json_text: &str) -> Result<CoreValue, String> {
    validate_json_rfc8259(json_text)?;
    let raw = read_json(json_text).map_err(fail_msg)?;
    value_to_core_value(&raw)
}

fn core_value_to_value(val: &CoreValue) -> Result<Value, String> {
    match val {
        CoreValue::Null => Ok(Value::Null),
        CoreValue::Bool(b) => Ok(Value::Bool(*b)),
        CoreValue::Int(i) => Ok(Value::Int(Num::from_big(i.clone()))),
        CoreValue::Float(f) => {
            if !f.is_finite() {
                return Err("non-finite CoreValue float".into());
            }
            Ok(Value::Float(if *f == 0.0 { 0.0 } else { *f }))
        }
        CoreValue::Str(s) => Ok(Value::Str(s.clone().into())),
        CoreValue::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for it in items {
                out.push(core_value_to_value(it)?);
            }
            Ok(Value::JArr(Rc::new(out)))
        }
        CoreValue::Object(entries) => {
            let mut out = Vec::with_capacity(entries.len());
            for (k, v) in entries {
                out.push((k.clone(), core_value_to_value(v)?));
            }
            Ok(Value::JObj(Rc::new(out)))
        }
    }
}

// ---------------- low-level IR builders ----------------

/// 1:1 `IrType` constructors matching `decl-ts/src/core-model.ts`.
pub mod t {
    use crate::ir::{canonical_float, IrBound, IrExpr, IrMember, IrScalar, IrType};

    /// Primitive type by name.
    pub fn prim(name: &str) -> IrType {
        IrType::Prim(name.to_string())
    }
    /// `int` primitive type.
    pub fn int() -> IrType {
        IrType::Prim("int".into())
    }
    /// `uint` primitive type.
    pub fn uint() -> IrType {
        IrType::Prim("uint".into())
    }
    /// `float` primitive type.
    pub fn float() -> IrType {
        IrType::Prim("float".into())
    }
    /// `bool` primitive type.
    pub fn bool() -> IrType {
        IrType::Prim("bool".into())
    }
    /// `string` primitive type.
    pub fn string() -> IrType {
        IrType::Prim("string".into())
    }
    /// `null` primitive type.
    pub fn null_type() -> IrType {
        IrType::Prim("null".into())
    }
    /// Integer bound from decimal string or integer.
    pub fn b_int(v: impl ToString) -> IrBound {
        IrBound::Int(v.to_string())
    }
    /// Finite float bound.
    pub fn b_float(v: f64) -> IrBound {
        IrBound::Float(canonical_float(v).expect("finite float bound"))
    }
    /// Named constant bound.
    pub fn b_const(name: &str) -> IrBound {
        IrBound::Const(name.to_string())
    }
    /// Literal singleton type.
    pub fn lit(value: IrScalar) -> IrType {
        IrType::Lit(value)
    }
    /// Numeric range type (`lo..hi` or `lo..<hi`).
    pub fn range(lo: IrBound, hi: IrBound, excl: bool) -> IrType {
        IrType::Range { lo, hi, excl }
    }
    /// Regex pattern string type.
    pub fn pattern(re: &str) -> IrType {
        IrType::Pattern(re.to_string())
    }
    /// Record type.
    pub fn record(members: Vec<IrMember>, open: bool) -> IrType {
        IrType::Record { members, open }
    }
    /// Map type `{[K]: V}`.
    pub fn map(key: IrType, val: IrType) -> IrType {
        IrType::Map {
            key: Box::new(key),
            val: Box::new(val),
        }
    }
    /// Array type with optional size range.
    pub fn array(elem: IrType, lo: Option<IrBound>, hi: Option<IrBound>, excl: bool) -> IrType {
        IrType::Array {
            elem: Box::new(elem),
            lo,
            hi,
            excl,
        }
    }
    /// Union type `A | B`.
    pub fn union(arms: Vec<IrType>) -> IrType {
        IrType::Union(arms)
    }
    /// Nullable shorthand `T | null`.
    pub fn nullable(base: IrType) -> IrType {
        IrType::Union(vec![base, IrType::Prim("null".into())])
    }
    /// Intersection type `A & B`.
    pub fn isect(arms: Vec<IrType>) -> IrType {
        IrType::Isect(arms)
    }
    /// Function type.
    pub fn func(params: Vec<IrType>, ret: IrType) -> IrType {
        IrType::Func {
            params,
            ret: Box::new(ret),
        }
    }
    /// Named type application, predicates, or extension.
    pub fn named(name: &str, args: Vec<IrType>, preds: Vec<IrExpr>, ext: Option<IrType>) -> IrType {
        IrType::Named {
            name: name.to_string(),
            args,
            preds,
            ext: ext.map(Box::new),
        }
    }
    /// `ref<Target>` reference type.
    pub fn r#ref(target: IrType) -> IrType {
        IrType::Named {
            name: "ref".into(),
            args: vec![target],
            preds: Vec::new(),
            ext: None,
        }
    }
    /// `quantity<Dim>` dimensional quantity type.
    pub fn quantity(dim: &str) -> IrType {
        IrType::Named {
            name: "quantity".into(),
            args: vec![IrType::Named {
                name: dim.to_string(),
                args: Vec::new(),
                preds: Vec::new(),
                ext: None,
            }],
            preds: Vec::new(),
            ext: None,
        }
    }
}

/// 1:1 `IrMember`, `IrElseTail`, and `IrAnnotation` constructors.
pub mod m {
    use crate::ir::{
        IrAnnotation, IrElseTail, IrExpr, IrMember, IrMemberBody, IrOrigin, IrSeverity,
        IrTemplatePart, IrType,
    };

    /// Required member `name: ty`.
    pub fn required(name: &str, ty: IrType) -> IrMember {
        IrMember {
            body: IrMemberBody::Required {
                name: name.to_string(),
                ty,
            },
            annotations: Vec::new(),
            origin: None,
        }
    }
    /// Optional member `name?: ty`.
    pub fn optional(name: &str, ty: IrType) -> IrMember {
        IrMember {
            body: IrMemberBody::Optional {
                name: name.to_string(),
                ty,
            },
            annotations: Vec::new(),
            origin: None,
        }
    }
    /// Defaulted member `name?: ty = expr`.
    pub fn defaulted(name: &str, ty: IrType, expr: IrExpr) -> IrMember {
        IrMember {
            body: IrMemberBody::Defaulted {
                name: name.to_string(),
                ty,
                expr,
            },
            annotations: Vec::new(),
            origin: None,
        }
    }
    /// Derived member `name [: ty] = expr`.
    pub fn derived(name: &str, ty: Option<IrType>, expr: IrExpr) -> IrMember {
        IrMember {
            body: IrMemberBody::Derived {
                name: name.to_string(),
                ty,
                expr,
            },
            annotations: Vec::new(),
            origin: None,
        }
    }
    /// Hidden helper member `name$ [: ty] = expr`.
    pub fn hidden(name: &str, ty: Option<IrType>, expr: IrExpr) -> IrMember {
        IrMember {
            body: IrMemberBody::Hidden {
                name: name.to_string(),
                ty,
                expr,
            },
            annotations: Vec::new(),
            origin: None,
        }
    }
    /// Lexical context declaration (`$parent`, `$root`, `$key`).
    pub fn context(variable: &str, ty: IrType) -> IrMember {
        IrMember {
            body: IrMemberBody::Context {
                variable: variable.to_string(),
                ty,
            },
            annotations: Vec::new(),
            origin: None,
        }
    }
    /// Assertion constraint `assert name: cond [else tail]`.
    pub fn assert(name: &str, cond: IrExpr, tail: Option<IrElseTail>) -> IrMember {
        IrMember {
            body: IrMemberBody::Assert {
                name: name.to_string(),
                cond,
                tail,
            },
            annotations: Vec::new(),
            origin: None,
        }
    }
    /// Guarded member block `when cond { ... }`.
    pub fn when(cond: IrExpr, body: Vec<IrMember>) -> IrMember {
        IrMember {
            body: IrMemberBody::When { cond, body },
            annotations: Vec::new(),
            origin: None,
        }
    }
    /// Inline `else` tail.
    pub fn inline(severity: IrSeverity, template: Vec<IrTemplatePart>) -> IrElseTail {
        IrElseTail::Inline { severity, template }
    }
    /// Named `diagnostic` reference tail.
    pub fn ref_tail(name: &str, args: Vec<IrExpr>) -> IrElseTail {
        IrElseTail::Ref {
            name: name.to_string(),
            args,
        }
    }
    /// Annotation node.
    pub fn ann(name: &str, args: Vec<IrExpr>, origin: Option<IrOrigin>) -> IrAnnotation {
        IrAnnotation {
            name: name.to_string(),
            args,
            origin,
        }
    }
}

/// 1:1 `IrExpr` constructors (syntax-free, no `paren` node).
pub mod e {
    use crate::ir::{
        canonical_float, IrArrItem, IrExpr, IrForClause, IrMatchArm, IrObjEntry, IrScalar,
        IrTemplatePart, IrType,
    };
    use num_bigint::BigInt;

    /// `null` literal expression.
    pub fn null() -> IrExpr {
        IrExpr::Lit(IrScalar::Null)
    }
    /// Boolean literal expression.
    pub fn bool(v: bool) -> IrExpr {
        IrExpr::Lit(IrScalar::Bool(v))
    }
    /// Integer literal expression.
    pub fn int(v: impl Into<BigInt>) -> IrExpr {
        IrExpr::Lit(IrScalar::Int(v.into().to_string()))
    }
    /// Finite float literal expression.
    pub fn float(v: f64) -> IrExpr {
        IrExpr::Lit(IrScalar::Float(
            canonical_float(v).expect("finite float literal"),
        ))
    }
    /// String literal expression.
    pub fn str(v: &str) -> IrExpr {
        IrExpr::Lit(IrScalar::Str(v.to_string()))
    }
    /// Quantity literal expression.
    pub fn quantity(num: &str, unit: &str) -> IrExpr {
        IrExpr::Quantity {
            num: num.to_string(),
            unit: unit.to_string(),
        }
    }
    /// Text part inside a template string.
    pub fn text(s: &str) -> IrTemplatePart {
        IrTemplatePart::Text(s.to_string())
    }
    /// Interpolated expression part inside a template string.
    pub fn t_expr(ex: IrExpr) -> IrTemplatePart {
        IrTemplatePart::Expr(ex)
    }
    /// Interpolated template expression.
    pub fn template(parts: Vec<IrTemplatePart>) -> IrExpr {
        IrExpr::Template(parts)
    }
    /// Identifier or qualified name reference.
    pub fn name(name: &str) -> IrExpr {
        IrExpr::Name(name.to_string())
    }
    /// Context variable (`$this`, `$parent`, `$root`, `$key`, `$path`).
    pub fn ctx(name: &str) -> IrExpr {
        IrExpr::Ctx(name.to_string())
    }
    /// `$referrers(ty, member)` expression.
    pub fn referrers(ty: &str, member: &str) -> IrExpr {
        IrExpr::Referrers {
            ty: ty.to_string(),
            member: member.to_string(),
        }
    }
    /// Key-value object entry.
    pub fn kv(key: &str, val: IrExpr) -> IrObjEntry {
        IrObjEntry::Kv {
            key: key.to_string(),
            val,
        }
    }
    /// Spread object entry.
    pub fn obj_spread(expr: IrExpr) -> IrObjEntry {
        IrObjEntry::Spread(expr)
    }
    /// Object literal expression.
    pub fn obj(entries: Vec<IrObjEntry>) -> IrExpr {
        IrExpr::Obj(entries)
    }
    /// Array literal item.
    pub fn arr_item(expr: IrExpr, spread: bool) -> IrArrItem {
        IrArrItem { spread, expr }
    }
    /// Array literal expression from plain elements.
    pub fn arr(items: Vec<IrExpr>) -> IrExpr {
        IrExpr::Arr(
            items
                .into_iter()
                .map(|expr| IrArrItem {
                    spread: false,
                    expr,
                })
                .collect(),
        )
    }
    /// Comprehension generator clause.
    pub fn clause(v: &str, iter: IrExpr, filters: Vec<IrExpr>) -> IrForClause {
        IrForClause {
            v: v.to_string(),
            iter,
            filters,
        }
    }
    /// Array comprehension expression.
    pub fn comp(head: IrExpr, clauses: Vec<IrForClause>) -> IrExpr {
        IrExpr::Comp {
            head: Box::new(head),
            clauses,
        }
    }
    /// Map comprehension expression.
    pub fn mapcomp(key: IrExpr, val: IrExpr, clauses: Vec<IrForClause>) -> IrExpr {
        IrExpr::MapComp {
            key: Box::new(key),
            val: Box::new(val),
            clauses,
        }
    }
    /// Binary operator expression.
    pub fn bin(op: &str, l: IrExpr, r: IrExpr) -> IrExpr {
        IrExpr::Bin {
            op: op.to_string(),
            l: Box::new(l),
            r: Box::new(r),
        }
    }
    /// Unary operator expression.
    pub fn un(op: &str, x: IrExpr) -> IrExpr {
        IrExpr::Un {
            op: op.to_string(),
            x: Box::new(x),
        }
    }
    /// Conditional expression.
    pub fn if_else(c: IrExpr, t_branch: IrExpr, f_branch: IrExpr) -> IrExpr {
        IrExpr::If {
            c: Box::new(c),
            t: Box::new(t_branch),
            f: Box::new(f_branch),
        }
    }
    /// Lambda expression.
    pub fn lambda(params: Vec<&str>, body: IrExpr) -> IrExpr {
        IrExpr::Lambda {
            params: params.into_iter().map(str::to_string).collect(),
            body: Box::new(body),
        }
    }
    /// Call expression.
    pub fn call(fun: IrExpr, args: Vec<IrExpr>) -> IrExpr {
        IrExpr::Call {
            fun: Box::new(fun),
            args,
        }
    }
    /// Member access expression (`x.name` or `x?.name`).
    pub fn member(x: IrExpr, name: &str, safe: bool) -> IrExpr {
        IrExpr::Member {
            x: Box::new(x),
            name: name.to_string(),
            safe,
        }
    }
    /// Index access expression (`x[i]`).
    pub fn index(x: IrExpr, i: IrExpr) -> IrExpr {
        IrExpr::Index {
            x: Box::new(x),
            i: Box::new(i),
        }
    }
    /// Record patch expression (`base with patch`).
    pub fn with(base: IrExpr, patch: IrExpr) -> IrExpr {
        IrExpr::With {
            base: Box::new(base),
            patch: Box::new(patch),
        }
    }
    /// Regex pattern expression.
    pub fn pattern(re: &str) -> IrExpr {
        IrExpr::Pattern(re.to_string())
    }
    /// Match arm constructor.
    pub fn arm(v: &str, ty: Option<IrType>, body: IrExpr) -> IrMatchArm {
        IrMatchArm {
            v: v.to_string(),
            ty,
            body,
        }
    }
    /// Match expression.
    pub fn r#match(subject: IrExpr, arms: Vec<IrMatchArm>) -> IrExpr {
        IrExpr::Match {
            subject: Box::new(subject),
            arms,
        }
    }
}

/// 1:1 `IrDecl` constructors.
pub mod d {
    use crate::ir::{
        IrAnnotation, IrDecl, IrDeclBody, IrDimTerm, IrElseTail, IrExpr, IrImportItem, IrOrigin,
        IrSeverity, IrTemplatePart, IrType, IrTypeParam, IrTypedParam,
    };

    fn wrap(
        body: IrDeclBody,
        exported: bool,
        annotations: Vec<IrAnnotation>,
        origin: Option<IrOrigin>,
    ) -> IrDecl {
        IrDecl {
            body,
            exported,
            annotations,
            origin,
        }
    }

    /// Type declaration.
    pub fn type_decl(
        name: &str,
        params: Vec<IrTypeParam>,
        ty: IrType,
        tail: Option<IrElseTail>,
        exported: bool,
    ) -> IrDecl {
        wrap(
            IrDeclBody::Type {
                name: name.to_string(),
                params,
                ty,
                tail,
            },
            exported,
            Vec::new(),
            None,
        )
    }
    /// Constant declaration.
    pub fn const_decl(name: &str, ty: Option<IrType>, expr: IrExpr, exported: bool) -> IrDecl {
        wrap(
            IrDeclBody::Const {
                name: name.to_string(),
                ty,
                expr,
            },
            exported,
            Vec::new(),
            None,
        )
    }
    /// Function declaration.
    pub fn func_decl(
        name: &str,
        params: Vec<IrTypedParam>,
        ret: Option<IrType>,
        body: IrExpr,
        exported: bool,
    ) -> IrDecl {
        wrap(
            IrDeclBody::Func {
                name: name.to_string(),
                params,
                ret,
                body,
            },
            exported,
            Vec::new(),
            None,
        )
    }
    /// Output root declaration.
    pub fn output(name: &str, ty: IrType, expr: IrExpr, exported: bool) -> IrDecl {
        wrap(
            IrDeclBody::Output {
                name: name.to_string(),
                ty,
                expr,
            },
            exported,
            Vec::new(),
            None,
        )
    }
    /// Input root declaration.
    pub fn input(name: &str, ty: IrType, fallback: Option<IrExpr>, exported: bool) -> IrDecl {
        wrap(
            IrDeclBody::Input {
                name: name.to_string(),
                ty,
                fallback,
            },
            exported,
            Vec::new(),
            None,
        )
    }
    /// Diagnostic template declaration.
    pub fn diagnostic(
        name: &str,
        params: Vec<IrTypedParam>,
        severity: IrSeverity,
        template: Vec<IrTemplatePart>,
        exported: bool,
    ) -> IrDecl {
        wrap(
            IrDeclBody::Diagnostic {
                name: name.to_string(),
                params,
                severity,
                template,
            },
            exported,
            Vec::new(),
            None,
        )
    }
    /// Dimension declaration.
    pub fn dimension(name: &str, terms: Option<Vec<IrDimTerm>>, exported: bool) -> IrDecl {
        wrap(
            IrDeclBody::Dimension {
                name: name.to_string(),
                terms,
            },
            exported,
            Vec::new(),
            None,
        )
    }
    /// Unit declaration.
    pub fn unit(
        name: &str,
        dim: Option<&str>,
        factor: Option<IrExpr>,
        base: Option<&str>,
        exported: bool,
    ) -> IrDecl {
        wrap(
            IrDeclBody::Unit {
                name: name.to_string(),
                dim: dim.map(str::to_string),
                factor,
                base: base.map(str::to_string),
            },
            exported,
            Vec::new(),
            None,
        )
    }
    /// Named import declaration.
    pub fn import_names(from: &str, names: Vec<IrImportItem>) -> IrDecl {
        wrap(
            IrDeclBody::Import {
                from: from.to_string(),
                names: Some(names),
                ns: None,
            },
            false,
            Vec::new(),
            None,
        )
    }
    /// Namespace import declaration.
    pub fn import_ns(from: &str, ns: &str) -> IrDecl {
        wrap(
            IrDeclBody::Import {
                from: from.to_string(),
                names: None,
                ns: Some(ns.to_string()),
            },
            false,
            Vec::new(),
            None,
        )
    }
    /// Re-export declaration.
    pub fn re_export(from: &str, names: Vec<IrImportItem>) -> IrDecl {
        wrap(
            IrDeclBody::ReExport {
                from: from.to_string(),
                names,
            },
            false,
            Vec::new(),
            None,
        )
    }
}

/// Imperative builder for constructing an [`IrModule`] without `.decl` syntax.
#[derive(Debug, Default)]
pub struct ModelBuilder {
    decls: Vec<IrDecl>,
}

impl ModelBuilder {
    /// Create an empty builder.
    pub fn new() -> Self {
        Self { decls: Vec::new() }
    }

    /// Append a prebuilt declaration.
    pub fn push(&mut self, decl: IrDecl) -> &mut Self {
        self.decls.push(decl);
        self
    }

    /// Add a `type` declaration.
    pub fn r#type(
        &mut self,
        name: &str,
        ty: IrType,
        params: Vec<IrTypeParam>,
        tail: Option<IrElseTail>,
        exported: bool,
    ) -> &mut Self {
        self.decls
            .push(d::type_decl(name, params, ty, tail, exported));
        self
    }

    /// Add a `const` declaration.
    pub fn r#const(
        &mut self,
        name: &str,
        expr: IrExpr,
        ty: Option<IrType>,
        exported: bool,
    ) -> &mut Self {
        self.decls.push(d::const_decl(name, ty, expr, exported));
        self
    }

    /// Add a `func` declaration.
    pub fn func(
        &mut self,
        name: &str,
        params: Vec<IrTypedParam>,
        body: IrExpr,
        ret: Option<IrType>,
        exported: bool,
    ) -> &mut Self {
        self.decls
            .push(d::func_decl(name, params, ret, body, exported));
        self
    }

    /// Add an `output` root declaration.
    pub fn output(&mut self, name: &str, ty: IrType, expr: IrExpr, exported: bool) -> &mut Self {
        self.decls.push(d::output(name, ty, expr, exported));
        self
    }

    /// Add an `input` root declaration.
    pub fn input(
        &mut self,
        name: &str,
        ty: IrType,
        fallback: Option<IrExpr>,
        exported: bool,
    ) -> &mut Self {
        self.decls.push(d::input(name, ty, fallback, exported));
        self
    }

    /// Add a `diagnostic` template declaration.
    pub fn diagnostic(
        &mut self,
        name: &str,
        params: Vec<IrTypedParam>,
        severity: IrSeverity,
        template: Vec<IrTemplatePart>,
        exported: bool,
    ) -> &mut Self {
        self.decls
            .push(d::diagnostic(name, params, severity, template, exported));
        self
    }

    /// Add a `dimension` declaration.
    pub fn dimension(
        &mut self,
        name: &str,
        terms: Option<Vec<IrDimTerm>>,
        exported: bool,
    ) -> &mut Self {
        self.decls.push(d::dimension(name, terms, exported));
        self
    }

    /// Add a `unit` declaration.
    pub fn unit(
        &mut self,
        name: &str,
        dim: Option<&str>,
        factor: Option<IrExpr>,
        base: Option<&str>,
        exported: bool,
    ) -> &mut Self {
        self.decls.push(d::unit(name, dim, factor, base, exported));
        self
    }

    /// Materialize accumulated declarations into an [`IrModule`].
    pub fn build_module(&self, id: &str, origin: Option<IrOrigin>) -> IrModule {
        IrModule {
            id: id.to_string(),
            declarations: self.decls.clone(),
            origin,
        }
    }
}

/// Construct a single-module [`IrEnvelope`] using [`ModelBuilder`].
pub fn define_model(
    id: &str,
    build: impl FnOnce(&mut ModelBuilder),
    origin: Option<IrOrigin>,
    extensions: Vec<String>,
) -> IrEnvelope {
    let mut mb = ModelBuilder::new();
    build(&mut mb);
    IrEnvelope {
        ir_version: IR_VERSION.to_string(),
        entry: id.to_string(),
        modules: vec![mb.build_module(id, origin)],
        extensions,
    }
}

/// Compose multiple [`IrModule`] entries into a multi-module [`IrEnvelope`].
pub fn define_universe(entry: &str, modules: Vec<IrModule>, extensions: Vec<String>) -> IrEnvelope {
    IrEnvelope {
        ir_version: IR_VERSION.to_string(),
        entry: entry.to_string(),
        modules,
        extensions,
    }
}

// ---------------- compilation, execution, validation, inspection ----------------

/// Options controlling IR compilation.
#[derive(Debug, Clone, Default)]
pub struct CompileOptions {
    /// Extension identifiers permitted by the caller (`[]` enforces strict portability).
    pub allow_extensions: Vec<String>,
}

/// Result of compiling an [`IrEnvelope`].
#[derive(Debug)]
pub struct CompileResult {
    /// Whether compilation and static checking succeeded with zero error diagnostics.
    pub ok: bool,
    /// Compiled model handle when `ok` is `true`.
    pub model: Option<CompiledModel>,
    /// Static diagnostics produced during validation, linking, and checking.
    pub diagnostics: Vec<CoreDiagnostic>,
    /// `true` iff `envelope.extensions` is empty.
    pub portable: bool,
}

/// Result of validating inputs against a [`CompiledModel`].
#[derive(Debug, Clone)]
pub struct ValidateResult {
    /// Whether validation succeeded with no error diagnostics.
    pub ok: bool,
    /// Ordered compile warnings and runtime diagnostics.
    pub diagnostics: Vec<CoreDiagnostic>,
    /// `true` iff the underlying envelope declared no extensions.
    pub portable: bool,
}

/// Options controlling [`CompiledModel::evaluate`].
#[derive(Debug, Clone, Default)]
pub struct EvaluateOptions {
    /// Optional document bindings keyed by input name.
    pub inputs: IndexMap<String, CoreInput>,
    /// Output root names to materialize (`[]` selects all exported entry outputs).
    pub outputs: Vec<String>,
}

/// Result of evaluating a [`CompiledModel`].
#[derive(Debug, Clone)]
pub struct EvaluateResult {
    /// Whether evaluation succeeded with zero error diagnostics.
    pub ok: bool,
    /// Canonical UTF-8 JSON per output root name.
    pub outputs_json: IndexMap<String, String>,
    /// Lossless [`CoreValue`] per output root name.
    pub outputs_value: IndexMap<String, CoreValue>,
    /// Ordered compile warnings and runtime diagnostics.
    pub diagnostics: Vec<CoreDiagnostic>,
    /// `true` iff the underlying envelope declared no extensions.
    pub portable: bool,
}

/// Member entry inside [`TypeSummary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberSummary {
    /// Member name.
    pub name: String,
    /// Member kind (`required`, `optional`, `defaulted`, `derived`, `hidden`).
    pub kind: String,
    /// Whether a type annotation is declared.
    pub has_type: bool,
}

/// Outbound reference entry inside [`TypeSummary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefSummary {
    /// Declaring member name.
    pub member: String,
    /// Referenced target type expression.
    pub target: String,
}

/// `$referrers` query entry inside [`TypeSummary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferrerSummary {
    /// Derived/defaulted/hidden member performing the query.
    pub in_member: String,
    /// Queried referring type.
    pub source_type: String,
    /// Queried referring field.
    pub source_member: String,
}

/// Constraint entry inside [`TypeSummary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstraintSummary {
    /// Constraint identifier or type name.
    pub name: String,
    /// Effective diagnostic severity (`error`, `warn`, or `info`).
    pub severity: String,
}

/// Structural summary of a declared type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeSummary {
    /// Type name.
    pub name: String,
    /// Whether exported.
    pub exported: bool,
    /// Generic parameter names.
    pub params: Vec<String>,
    /// Underlying `IrType` kind string.
    pub kind: String,
    /// Whether record allows extra keys (`...`).
    pub open: bool,
    /// Summarized members.
    pub members: Vec<MemberSummary>,
    /// Outbound `ref<T>` references.
    pub refs: Vec<RefSummary>,
    /// Outbound `$referrers` queries.
    pub referrers: Vec<ReferrerSummary>,
    /// Declared assertions/tails.
    pub constraints: Vec<ConstraintSummary>,
}

/// Structural summary of an `input` root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputSummary {
    /// Input name.
    pub name: String,
    /// Whether exported.
    pub exported: bool,
    /// Whether a fallback expression exists.
    pub has_fallback: bool,
}

/// Structural summary of an `output` root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputSummary {
    /// Output name.
    pub name: String,
    /// Whether exported.
    pub exported: bool,
}

/// Structural summary of a `diagnostic` template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticSummary {
    /// Template name.
    pub name: String,
    /// Declared severity.
    pub severity: String,
    /// Whether exported.
    pub exported: bool,
}

/// Structural summary of a module in [`ModelSummary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleSummary {
    /// Module identifier.
    pub id: String,
    /// Types declared in this module.
    pub types: Vec<TypeSummary>,
    /// Inputs declared in this module.
    pub inputs: Vec<InputSummary>,
    /// Outputs declared in this module.
    pub outputs: Vec<OutputSummary>,
    /// Diagnostic templates declared in this module.
    pub diagnostics: Vec<DiagnosticSummary>,
}

/// Deterministic structural summary returned by [`CompiledModel::inspect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSummary {
    /// Wire IR version.
    pub ir_version: String,
    /// Entry module identifier.
    pub entry: String,
    /// `true` when zero extensions are declared.
    pub portable: bool,
    /// Ordered module summaries.
    pub modules: Vec<ModuleSummary>,
}

impl ModelSummary {
    /// Serialize the inspection summary to compact single-line JSON matching `decl-ts` key order.
    pub fn to_json(&self) -> String {
        let mods: Vec<String> = self
            .modules
            .iter()
            .map(|ms| {
                let types: Vec<String> = ms
                    .types
                    .iter()
                    .map(|ts| {
                        let params = ts
                            .params
                            .iter()
                            .map(|p| json_str(p))
                            .collect::<Vec<_>>()
                            .join(",");
                        let members = ts
                            .members
                            .iter()
                            .map(|mb| {
                                format!(
                                    "{{\"name\":{},\"kind\":{},\"has_type\":{}}}",
                                    json_str(&mb.name),
                                    json_str(&mb.kind),
                                    mb.has_type
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(",");
                        let refs = ts
                            .refs
                            .iter()
                            .map(|rf| {
                                format!(
                                    "{{\"member\":{},\"target\":{}}}",
                                    json_str(&rf.member),
                                    json_str(&rf.target)
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(",");
                        let referrers = ts
                            .referrers
                            .iter()
                            .map(|rq| {
                                format!(
                                    "{{\"in_member\":{},\"source_type\":{},\"source_member\":{}}}",
                                    json_str(&rq.in_member),
                                    json_str(&rq.source_type),
                                    json_str(&rq.source_member)
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(",");
                        let constraints = ts
                            .constraints
                            .iter()
                            .map(|cs| {
                                format!(
                                    "{{\"name\":{},\"severity\":{}}}",
                                    json_str(&cs.name),
                                    json_str(&cs.severity)
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(",");
                        format!(
                            "{{\"name\":{},\"exported\":{},\"params\":[{params}],\"kind\":{},\"open\":{},\"members\":[{members}],\"refs\":[{refs}],\"referrers\":[{referrers}],\"constraints\":[{constraints}]}}",
                            json_str(&ts.name),
                            ts.exported,
                            json_str(&ts.kind),
                            ts.open
                        )
                    })
                    .collect();
                let inputs: Vec<String> = ms
                    .inputs
                    .iter()
                    .map(|i| {
                        format!(
                            "{{\"name\":{},\"exported\":{},\"has_fallback\":{}}}",
                            json_str(&i.name),
                            i.exported,
                            i.has_fallback
                        )
                    })
                    .collect();
                let outputs: Vec<String> = ms
                    .outputs
                    .iter()
                    .map(|o| format!("{{\"name\":{},\"exported\":{}}}", json_str(&o.name), o.exported))
                    .collect();
                let diagnostics: Vec<String> = ms
                    .diagnostics
                    .iter()
                    .map(|d| {
                        format!(
                            "{{\"name\":{},\"severity\":{},\"exported\":{}}}",
                            json_str(&d.name),
                            json_str(&d.severity),
                            d.exported
                        )
                    })
                    .collect();
                format!(
                    "{{\"id\":{},\"types\":[{}],\"inputs\":[{}],\"outputs\":[{}],\"diagnostics\":[{}]}}",
                    json_str(&ms.id),
                    types.join(","),
                    inputs.join(","),
                    outputs.join(","),
                    diagnostics.join(",")
                )
            })
            .collect();
        format!(
            "{{\"ir_version\":{},\"entry\":{},\"portable\":{},\"modules\":[{}]}}",
            json_str(&self.ir_version),
            json_str(&self.entry),
            self.portable,
            mods.join(",")
        )
    }
}

fn type_kind_str(ty: &IrType) -> &'static str {
    match ty {
        IrType::Prim(_) => "prim",
        IrType::Lit(_) => "lit",
        IrType::Range { .. } => "range",
        IrType::Pattern(_) => "pattern",
        IrType::Record { .. } => "record",
        IrType::Map { .. } => "map",
        IrType::Array { .. } => "array",
        IrType::Union(_) => "union",
        IrType::Isect(_) => "isect",
        IrType::Func { .. } => "func",
        IrType::Named { .. } => "named",
    }
}

fn type_name_summary(ty: &IrType) -> String {
    match ty {
        IrType::Named { name, args, .. } => {
            if args.is_empty() {
                name.clone()
            } else {
                format!(
                    "{name}<{}>",
                    args.iter()
                        .map(type_name_summary)
                        .collect::<Vec<_>>()
                        .join(",")
                )
            }
        }
        IrType::Array { elem, .. } => format!("{}[]", type_name_summary(elem)),
        IrType::Map { key, val } => {
            format!(
                "{{[{}]:{}}}",
                type_name_summary(key),
                type_name_summary(val)
            )
        }
        IrType::Prim(name) => name.clone(),
        IrType::Pattern(_) => "pattern".into(),
        IrType::Range { .. } => "range".into(),
        IrType::Record { .. } => "record".into(),
        IrType::Union(arms) => arms
            .iter()
            .map(type_name_summary)
            .collect::<Vec<_>>()
            .join("|"),
        IrType::Isect(arms) => arms
            .iter()
            .map(type_name_summary)
            .collect::<Vec<_>>()
            .join("&"),
        IrType::Func { .. } => "func".into(),
        IrType::Lit(_) => "lit".into(),
    }
}

fn collect_refs_in_type(ty: &IrType, out: &mut Vec<String>) {
    match ty {
        IrType::Named {
            name, args, ext, ..
        } => {
            if name == "ref" && !args.is_empty() {
                out.push(type_name_summary(&args[0]));
            }
            for a in args {
                collect_refs_in_type(a, out);
            }
            if let Some(ex) = ext {
                collect_refs_in_type(ex, out);
            }
        }
        IrType::Array { elem, .. } => collect_refs_in_type(elem, out),
        IrType::Map { key, val } => {
            collect_refs_in_type(key, out);
            collect_refs_in_type(val, out);
        }
        IrType::Union(arms) | IrType::Isect(arms) => {
            for a in arms {
                collect_refs_in_type(a, out);
            }
        }
        IrType::Func { params, ret } => {
            for p in params {
                collect_refs_in_type(p, out);
            }
            collect_refs_in_type(ret, out);
        }
        IrType::Record { members, .. } => {
            for mem in members {
                match &mem.body {
                    IrMemberBody::Required { ty, .. }
                    | IrMemberBody::Optional { ty, .. }
                    | IrMemberBody::Defaulted { ty, .. }
                    | IrMemberBody::Context { ty, .. } => collect_refs_in_type(ty, out),
                    IrMemberBody::Derived { ty: Some(t), .. }
                    | IrMemberBody::Hidden { ty: Some(t), .. } => collect_refs_in_type(t, out),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn collect_referrers_in_expr(expr: &IrExpr, out: &mut Vec<(String, String)>) {
    match expr {
        IrExpr::Referrers { ty, member } => out.push((ty.clone(), member.clone())),
        IrExpr::Template(parts) => {
            for p in parts {
                if let IrTemplatePart::Expr(ex) = p {
                    collect_referrers_in_expr(ex, out);
                }
            }
        }
        IrExpr::Obj(entries) => {
            for en in entries {
                match en {
                    IrObjEntry::Kv { val, .. } => collect_referrers_in_expr(val, out),
                    IrObjEntry::Spread(ex) => collect_referrers_in_expr(ex, out),
                }
            }
        }
        IrExpr::Arr(items) => {
            for it in items {
                collect_referrers_in_expr(&it.expr, out);
            }
        }
        IrExpr::Comp { head, clauses } => {
            collect_referrers_in_expr(head, out);
            for c in clauses {
                collect_referrers_in_expr(&c.iter, out);
                for f in &c.filters {
                    collect_referrers_in_expr(f, out);
                }
            }
        }
        IrExpr::MapComp { key, val, clauses } => {
            collect_referrers_in_expr(key, out);
            collect_referrers_in_expr(val, out);
            for c in clauses {
                collect_referrers_in_expr(&c.iter, out);
                for f in &c.filters {
                    collect_referrers_in_expr(f, out);
                }
            }
        }
        IrExpr::Bin { l, r, .. } => {
            collect_referrers_in_expr(l, out);
            collect_referrers_in_expr(r, out);
        }
        IrExpr::Un { x, .. } | IrExpr::Member { x, .. } => collect_referrers_in_expr(x, out),
        IrExpr::If { c, t, f } => {
            collect_referrers_in_expr(c, out);
            collect_referrers_in_expr(t, out);
            collect_referrers_in_expr(f, out);
        }
        IrExpr::Lambda { body, .. } => collect_referrers_in_expr(body, out),
        IrExpr::Call { fun, args } => {
            collect_referrers_in_expr(fun, out);
            for a in args {
                collect_referrers_in_expr(a, out);
            }
        }
        IrExpr::Index { x, i } => {
            collect_referrers_in_expr(x, out);
            collect_referrers_in_expr(i, out);
        }
        IrExpr::With { base, patch } => {
            collect_referrers_in_expr(base, out);
            collect_referrers_in_expr(patch, out);
        }
        IrExpr::Match { subject, arms } => {
            collect_referrers_in_expr(subject, out);
            for a in arms {
                collect_referrers_in_expr(&a.body, out);
            }
        }
        IrExpr::Lit(_)
        | IrExpr::Quantity { .. }
        | IrExpr::Name(_)
        | IrExpr::Ctx(_)
        | IrExpr::Pattern(_) => {}
    }
}

fn summarize_record(
    members_list: &[IrMember],
    diag_sev: &HashMap<String, IrSeverity>,
    members_out: &mut Vec<MemberSummary>,
    refs_out: &mut Vec<RefSummary>,
    referrers_out: &mut Vec<ReferrerSummary>,
    constraints_out: &mut Vec<ConstraintSummary>,
) {
    for mem in members_list {
        match &mem.body {
            IrMemberBody::Required { name, ty } => {
                members_out.push(MemberSummary {
                    name: name.clone(),
                    kind: "required".into(),
                    has_type: true,
                });
                let mut targets = Vec::new();
                collect_refs_in_type(ty, &mut targets);
                for tgt in targets {
                    refs_out.push(RefSummary {
                        member: name.clone(),
                        target: tgt,
                    });
                }
            }
            IrMemberBody::Optional { name, ty } => {
                members_out.push(MemberSummary {
                    name: name.clone(),
                    kind: "optional".into(),
                    has_type: true,
                });
                let mut targets = Vec::new();
                collect_refs_in_type(ty, &mut targets);
                for tgt in targets {
                    refs_out.push(RefSummary {
                        member: name.clone(),
                        target: tgt,
                    });
                }
            }
            IrMemberBody::Defaulted { name, ty, expr } => {
                members_out.push(MemberSummary {
                    name: name.clone(),
                    kind: "defaulted".into(),
                    has_type: true,
                });
                let mut targets = Vec::new();
                collect_refs_in_type(ty, &mut targets);
                for tgt in targets {
                    refs_out.push(RefSummary {
                        member: name.clone(),
                        target: tgt,
                    });
                }
                let mut rq = Vec::new();
                collect_referrers_in_expr(expr, &mut rq);
                for (st, sm) in rq {
                    referrers_out.push(ReferrerSummary {
                        in_member: name.clone(),
                        source_type: st,
                        source_member: sm,
                    });
                }
            }
            IrMemberBody::Derived { name, ty, expr } => {
                members_out.push(MemberSummary {
                    name: name.clone(),
                    kind: "derived".into(),
                    has_type: ty.is_some(),
                });
                if let Some(t) = ty {
                    let mut targets = Vec::new();
                    collect_refs_in_type(t, &mut targets);
                    for tgt in targets {
                        refs_out.push(RefSummary {
                            member: name.clone(),
                            target: tgt,
                        });
                    }
                }
                let mut rq = Vec::new();
                collect_referrers_in_expr(expr, &mut rq);
                for (st, sm) in rq {
                    referrers_out.push(ReferrerSummary {
                        in_member: name.clone(),
                        source_type: st,
                        source_member: sm,
                    });
                }
            }
            IrMemberBody::Hidden { name, ty, expr } => {
                members_out.push(MemberSummary {
                    name: name.clone(),
                    kind: "hidden".into(),
                    has_type: ty.is_some(),
                });
                if let Some(t) = ty {
                    let mut targets = Vec::new();
                    collect_refs_in_type(t, &mut targets);
                    for tgt in targets {
                        refs_out.push(RefSummary {
                            member: name.clone(),
                            target: tgt,
                        });
                    }
                }
                let mut rq = Vec::new();
                collect_referrers_in_expr(expr, &mut rq);
                for (st, sm) in rq {
                    referrers_out.push(ReferrerSummary {
                        in_member: name.clone(),
                        source_type: st,
                        source_member: sm,
                    });
                }
            }
            IrMemberBody::Assert { name, tail, .. } => {
                let sev = match tail {
                    Some(IrElseTail::Inline { severity, .. }) => severity.as_str(),
                    Some(IrElseTail::Ref { name: rname, .. }) => diag_sev
                        .get(rname)
                        .copied()
                        .unwrap_or(IrSeverity::Error)
                        .as_str(),
                    None => "error",
                };
                constraints_out.push(ConstraintSummary {
                    name: name.clone(),
                    severity: sev.to_string(),
                });
            }
            IrMemberBody::When { body, .. } => {
                summarize_record(
                    body,
                    diag_sev,
                    members_out,
                    refs_out,
                    referrers_out,
                    constraints_out,
                );
            }
            IrMemberBody::Context { .. } => {}
        }
    }
}

fn build_summary(envelope: &IrEnvelope, portable: bool) -> ModelSummary {
    let mut diag_sev: HashMap<String, IrSeverity> = HashMap::new();
    for m in &envelope.modules {
        for d in &m.declarations {
            if let IrDeclBody::Diagnostic { name, severity, .. } = &d.body {
                diag_sev.insert(name.clone(), *severity);
            }
        }
    }
    let modules = envelope
        .modules
        .iter()
        .map(|mod_ir| {
            let mut types = Vec::new();
            let mut inputs = Vec::new();
            let mut outputs = Vec::new();
            let mut diagnostics = Vec::new();
            for decl in &mod_ir.declarations {
                match &decl.body {
                    IrDeclBody::Type {
                        name,
                        params,
                        ty,
                        tail,
                    } => {
                        let mut members = Vec::new();
                        let mut refs = Vec::new();
                        let mut referrers = Vec::new();
                        let mut constraints = Vec::new();
                        let rec = match ty {
                            IrType::Record { members: rm, open } => Some((rm.as_slice(), *open)),
                            IrType::Named { ext: Some(ex), .. } => match &**ex {
                                IrType::Record { members: rm, open } => {
                                    Some((rm.as_slice(), *open))
                                }
                                _ => None,
                            },
                            _ => None,
                        };
                        if let Some((rm, _)) = rec {
                            summarize_record(
                                rm,
                                &diag_sev,
                                &mut members,
                                &mut refs,
                                &mut referrers,
                                &mut constraints,
                            );
                        }
                        if let Some(tl) = tail {
                            let sev = match tl {
                                IrElseTail::Inline { severity, .. } => severity.as_str(),
                                IrElseTail::Ref { name: rname, .. } => diag_sev
                                    .get(rname)
                                    .copied()
                                    .unwrap_or(IrSeverity::Error)
                                    .as_str(),
                            };
                            constraints.push(ConstraintSummary {
                                name: name.clone(),
                                severity: sev.to_string(),
                            });
                        }
                        types.push(TypeSummary {
                            name: name.clone(),
                            exported: decl.exported,
                            params: params.iter().map(|p| p.name.clone()).collect(),
                            kind: type_kind_str(ty).into(),
                            open: rec.map(|(_, o)| o).unwrap_or(false),
                            members,
                            refs,
                            referrers,
                            constraints,
                        });
                    }
                    IrDeclBody::Input { name, fallback, .. } => {
                        inputs.push(InputSummary {
                            name: name.clone(),
                            exported: decl.exported,
                            has_fallback: fallback.is_some(),
                        });
                    }
                    IrDeclBody::Output { name, .. } => {
                        outputs.push(OutputSummary {
                            name: name.clone(),
                            exported: decl.exported,
                        });
                    }
                    IrDeclBody::Diagnostic { name, severity, .. } => {
                        diagnostics.push(DiagnosticSummary {
                            name: name.clone(),
                            severity: severity.as_str().into(),
                            exported: decl.exported,
                        });
                    }
                    _ => {}
                }
            }
            ModuleSummary {
                id: mod_ir.id.clone(),
                types,
                inputs,
                outputs,
                diagnostics,
            }
        })
        .collect();
    ModelSummary {
        ir_version: envelope.ir_version.clone(),
        entry: envelope.entry.clone(),
        portable,
        modules,
    }
}

struct CompiledUnitMeta {
    id: String,
    default_source: String,
    decl_sources: Vec<(Loc, String)>,
    unit: ModuleUnit,
}

/// Compiled, static-checked Decl universe ready for validation, evaluation, and inspection.
#[derive(Debug)]
pub struct CompiledModel {
    entry_id: String,
    entry_file: String,
    units: Vec<CompiledUnitMeta>,
    compile_diags: Vec<CoreDiagnostic>,
    summary: ModelSummary,
    portable: bool,
}

impl std::fmt::Debug for CompiledUnitMeta {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledUnitMeta")
            .field("id", &self.id)
            .finish()
    }
}

impl CompiledModel {
    /// Return static diagnostics produced during linking and semantic checking.
    pub fn check(&self) -> Vec<CoreDiagnostic> {
        self.compile_diags.clone()
    }

    /// Return the deterministic structural summary of the compiled model.
    pub fn inspect(&self) -> &ModelSummary {
        &self.summary
    }

    fn bind_inputs(
        &self,
        modules: &[Rc<Module>],
        inputs: &IndexMap<String, CoreInput>,
    ) -> Result<Vec<Bind>, CoreDiagnostic> {
        let mut binds = Vec::new();
        for (name, src) in inputs {
            let mod_hit = modules
                .iter()
                .find(|m| m.env.inputs.borrow().contains_key(name));
            let Some(m) = mod_hit else {
                return Err(make_core_diagnostic(
                    &self.entry_file,
                    IrSeverity::Error,
                    format!("no input named {name}"),
                    name,
                    Some("E5002"),
                    None,
                    None,
                ));
            };
            let raw = match src {
                CoreInput::Json(text) => validate_json_rfc8259(text)
                    .and_then(|()| read_json(text).map_err(fail_msg))
                    .map_err(|err| {
                        make_core_diagnostic(
                            &self.entry_file,
                            IrSeverity::Error,
                            format!("bound document cannot be parsed: {err}"),
                            name,
                            Some("E6004"),
                            None,
                            None,
                        )
                    })?,
                CoreInput::Value(val) => core_value_to_value(val).map_err(|err| {
                    make_core_diagnostic(
                        &self.entry_file,
                        IrSeverity::Error,
                        format!("bound document cannot be parsed: {err}"),
                        name,
                        Some("E6004"),
                        None,
                        None,
                    )
                })?,
            };
            binds.push(Bind {
                module: Some(m.clone()),
                input: name.clone(),
                raw,
            });
        }
        Ok(binds)
    }

    fn run_with_inputs(
        &self,
        inputs: &IndexMap<String, CoreInput>,
    ) -> (
        Option<Rc<Module>>,
        Option<Rc<crate::engine::Engine>>,
        Vec<CoreDiagnostic>,
    ) {
        let units: Vec<ModuleUnit> = self
            .units
            .iter()
            .map(|u| ModuleUnit {
                id: u.unit.id.clone(),
                decls: u.unit.decls.clone(),
            })
            .collect();
        let linked = link_modules(&units, &self.entry_id);
        let Some(entry) = linked.entry else {
            return (None, None, self.compile_diags.clone());
        };
        let binds = match self.bind_inputs(&linked.modules, inputs) {
            Ok(b) => b,
            Err(diag) => {
                let mut all = self.compile_diags.clone();
                all.push(diag);
                return (None, None, all);
            }
        };
        let (eng, diags) = run_universe(&linked.modules, &entry, binds);
        let mut all = self.compile_diags.clone();
        for d in &diags {
            all.push(diag_to_core_diagnostic(&self.entry_file, d));
        }
        (Some(entry), Some(eng), all)
    }

    /// Validate bound inputs (or fallbacks) and return compile warnings + runtime diagnostics.
    pub fn validate(&self, inputs: &IndexMap<String, CoreInput>) -> ValidateResult {
        let (_, _, diagnostics) = self.run_with_inputs(inputs);
        let has_err = diagnostics.iter().any(|d| d.severity == IrSeverity::Error);
        ValidateResult {
            ok: !has_err,
            diagnostics,
            portable: self.portable,
        }
    }

    /// Evaluate requested or exported entry outputs, returning canonical JSON and lossless [`CoreValue`]s.
    pub fn evaluate(&self, options: &EvaluateOptions) -> EvaluateResult {
        let (entry_opt, eng_opt, diagnostics) = self.run_with_inputs(&options.inputs);
        let has_err = diagnostics.iter().any(|d| d.severity == IrSeverity::Error);
        let (Some(entry), Some(eng)) = (entry_opt, eng_opt) else {
            return EvaluateResult {
                ok: false,
                outputs_json: IndexMap::new(),
                outputs_value: IndexMap::new(),
                diagnostics,
                portable: self.portable,
            };
        };
        if has_err {
            return EvaluateResult {
                ok: false,
                outputs_json: IndexMap::new(),
                outputs_value: IndexMap::new(),
                diagnostics,
                portable: self.portable,
            };
        }
        let names: Vec<String> = if options.outputs.is_empty() {
            entry
                .decls
                .iter()
                .filter_map(|d| match (&d.body, d.exported) {
                    (crate::ast::DeclBody::Output { name, .. }, true) => Some(name.clone()),
                    _ => None,
                })
                .collect()
        } else {
            options.outputs.clone()
        };
        let mut outputs_json = IndexMap::new();
        let mut outputs_value = IndexMap::new();
        for name in names {
            let Some(val) = entry.env.root(&name) else {
                let mut err_diags = diagnostics;
                err_diags.push(make_core_diagnostic(
                    &self.entry_file,
                    IrSeverity::Error,
                    format!("no root named {name}"),
                    name,
                    Some("E5002"),
                    None,
                    None,
                ));
                return EvaluateResult {
                    ok: false,
                    outputs_json: IndexMap::new(),
                    outputs_value: IndexMap::new(),
                    diagnostics: err_diags,
                    portable: self.portable,
                };
            };
            let json_text = eng.serialize(&val, &name, false);
            match json_to_core_value(&json_text) {
                Ok(cv) => {
                    outputs_json.insert(name.clone(), json_text);
                    outputs_value.insert(name, cv);
                }
                Err(err) => {
                    let mut err_diags = diagnostics;
                    err_diags.push(make_core_diagnostic(
                        &self.entry_file,
                        IrSeverity::Error,
                        format!("failed to decode serialized output: {err}"),
                        name,
                        Some("E5001"),
                        None,
                        None,
                    ));
                    return EvaluateResult {
                        ok: false,
                        outputs_json: IndexMap::new(),
                        outputs_value: IndexMap::new(),
                        diagnostics: err_diags,
                        portable: self.portable,
                    };
                }
            }
        }
        EvaluateResult {
            ok: true,
            outputs_json,
            outputs_value,
            diagnostics,
            portable: self.portable,
        }
    }
}

/// Compile and statically validate an [`IrEnvelope`] without touching the filesystem or running `E4052`.
pub fn compile_model(envelope: &IrEnvelope, options: &CompileOptions) -> CompileResult {
    let entry_mod = envelope.modules.iter().find(|m| m.id == envelope.entry);
    let entry_file = entry_mod
        .and_then(|m| m.origin.as_ref().map(|o| o.source.as_str()))
        .unwrap_or(if envelope.entry.is_empty() {
            "<ir>"
        } else {
            envelope.entry.as_str()
        })
        .to_string();
    let structural = validate_ir_envelope(envelope, &entry_file);
    let portable = envelope.extensions.is_empty();
    if !structural.is_empty() {
        return CompileResult {
            ok: false,
            model: None,
            diagnostics: structural,
            portable,
        };
    }
    let allowed: HashSet<&str> = options
        .allow_extensions
        .iter()
        .map(String::as_str)
        .collect();
    let disallowed: Vec<&str> = envelope
        .extensions
        .iter()
        .map(String::as_str)
        .filter(|ext| !allowed.contains(*ext))
        .collect();
    if !disallowed.is_empty() {
        let diags = disallowed
            .into_iter()
            .map(|ext| {
                make_core_diagnostic(
                    &entry_file,
                    IrSeverity::Error,
                    format!(
                        "non-portable extension \"{ext}\" is not permitted in portable compilation mode"
                    ),
                    "$.extensions",
                    Some("E1003"),
                    None,
                    None,
                )
            })
            .collect();
        return CompileResult {
            ok: false,
            model: None,
            diagnostics: diags,
            portable: false,
        };
    }

    let mut units_meta: Vec<CompiledUnitMeta> = Vec::with_capacity(envelope.modules.len());
    for mod_ir in &envelope.modules {
        let decls = ir_to_decls(mod_ir);
        let mut decl_sources = Vec::new();
        for (decl_ir, decl_ast) in mod_ir.declarations.iter().zip(decls.iter()) {
            if let (Some(orig), Some(loc)) = (&decl_ir.origin, decl_ast.loc) {
                decl_sources.push((loc, orig.source.clone()));
            }
        }
        units_meta.push(CompiledUnitMeta {
            id: mod_ir.id.clone(),
            default_source: mod_ir
                .origin
                .as_ref()
                .map(|o| o.source.clone())
                .unwrap_or_else(|| mod_ir.id.clone()),
            decl_sources,
            unit: ModuleUnit {
                id: mod_ir.id.clone(),
                decls,
            },
        });
    }
    let meta_by_id: HashMap<&str, usize> = units_meta
        .iter()
        .enumerate()
        .map(|(i, u)| (u.id.as_str(), i))
        .collect();

    let raw_units: Vec<ModuleUnit> = units_meta
        .iter()
        .map(|u| ModuleUnit {
            id: u.unit.id.clone(),
            decls: u.unit.decls.clone(),
        })
        .collect();
    let linked = link_modules(&raw_units, &envelope.entry);

    let tag_meta_diag =
        |meta: Option<&CompiledUnitMeta>, d: &crate::semantics::Diag| -> CoreDiagnostic {
            let src_override = d.loc.and_then(|dl| {
                meta.and_then(|m| {
                    m.decl_sources
                        .iter()
                        .find(|(l, _)| *l == dl)
                        .map(|(_, s)| s.as_str())
                })
            });
            let file = src_override
                .or_else(|| meta.map(|m| m.default_source.as_str()))
                .unwrap_or(entry_file.as_str());
            diag_to_core_diagnostic(file, d)
        };

    let entry_meta =
        entry_mod.and_then(|em| meta_by_id.get(em.id.as_str()).map(|&i| &units_meta[i]));
    let mut diagnostics: Vec<CoreDiagnostic> = sort_diags(linked.diags)
        .iter()
        .map(|d| tag_meta_diag(entry_meta, d))
        .collect();
    for mod_linked in &linked.modules {
        let key = mod_linked.path.to_string_lossy();
        let meta = meta_by_id.get(key.as_ref()).map(|&i| &units_meta[i]);
        for d in check_semantic_module(&mod_linked.decls, Some(mod_linked.env.clone()), None) {
            diagnostics.push(tag_meta_diag(meta, &d));
        }
    }
    let has_err =
        diagnostics.iter().any(|d| d.severity == IrSeverity::Error) || linked.entry.is_none();
    if has_err {
        return CompileResult {
            ok: false,
            model: None,
            diagnostics,
            portable,
        };
    }
    let summary = build_summary(envelope, portable);
    let model = CompiledModel {
        entry_id: envelope.entry.clone(),
        entry_file,
        units: units_meta,
        compile_diags: diagnostics.clone(),
        summary,
        portable,
    };
    CompileResult {
        ok: true,
        model: Some(model),
        diagnostics,
        portable,
    }
}
