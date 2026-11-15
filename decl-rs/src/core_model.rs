//! Stage 1 Semantic Core builder, compiler, validator, evaluator, and inspector
//! operating purely on `decl-ir/v1` without filesystem I/O or surface checks (`E4052`).

use crate::ast::Loc;
use crate::checker::check_semantic_module;
use crate::engine::{ConstraintTraceEntry, Engine};
use crate::ir::{
    canonical_float, diag_to_core_diagnostic, fail_msg, ir_to_decls, make_core_diagnostic,
    validate_ir_envelope, validate_json_rfc8259, CoreDiagnostic, IrBound, IrDecl, IrDeclBody,
    IrDimTerm, IrElseTail, IrEnvelope, IrExpr, IrMember, IrMemberBody, IrModule, IrObjEntry,
    IrOrigin, IrSeverity, IrTemplatePart, IrType, IrTypeParam, IrTypedParam, IR_VERSION,
};
use crate::module::{
    link_modules, run_universe_with_options, Bind, Module, ModuleUnit, RunUniverseOptions,
};
use crate::qengine::programs::Programs;
use crate::semantics::{
    json_str, parse_path, path_str, read_json, seg_text, sort_diags, MKind, Num, Seg, SlotState,
    Value,
};
use indexmap::IndexMap;
use num_bigint::BigInt;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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

pub(crate) fn value_to_core_value(v: &Value) -> Result<CoreValue, String> {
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

pub(crate) fn core_value_to_value(val: &CoreValue) -> Result<Value, String> {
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

/// Single segment of a normalized runtime path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathSeg {
    /// Object field or map key segment.
    Key(String),
    /// Array element index segment.
    Index(usize),
}

/// Unified Stage 2 diagnostic issue returned by schema validators and runtime traces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaIssue {
    /// Optional diagnostic code (e.g. `E4001`, `E6001`).
    pub code: Option<String>,
    /// Optional constraint or rule identifier.
    pub id: Option<String>,
    /// Severity level (`error`, `warn`, or `info`).
    pub severity: IrSeverity,
    /// Rendered diagnostic message.
    pub message: String,
    /// Normalized path segments relative to the validated root value.
    pub path: Vec<PathSeg>,
    /// Normalized canonical Decl path string (e.g. `$.port`).
    pub decl_path: String,
}

/// Edge category in the static schema-level dependency graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DependencyEdgeKind {
    /// Structural type reference edge.
    Type,
    /// Bound constant, unit, or dimension edge.
    Bound,
    /// Record member read edge.
    Member,
    /// Reference field (`ref<T>`) edge.
    Ref,
    /// Inverse `$referrers` query edge.
    Referrers,
    /// `when` guard dependency edge.
    When,
    /// Named diagnostic template edge.
    Diagnostic,
    /// Lexical context variable (`$this`, `$parent`, `$root`) edge.
    Context,
    /// Module constant read edge.
    Const,
    /// Pure helper function call edge.
    Func,
    /// Input or output root read edge.
    Root,
}

impl DependencyEdgeKind {
    /// Return the wire/JSON string name of this edge kind.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Type => "type",
            Self::Bound => "bound",
            Self::Member => "member",
            Self::Ref => "ref",
            Self::Referrers => "referrers",
            Self::When => "when",
            Self::Diagnostic => "diagnostic",
            Self::Context => "context",
            Self::Const => "const",
            Self::Func => "func",
            Self::Root => "root",
        }
    }
}

/// Node category in the static schema-level dependency graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaticDependencyNodeKind {
    /// Type declaration node.
    Type,
    /// Record member node.
    Member,
    /// Record assertion node.
    Assert,
    /// Diagnostic template node.
    Diagnostic,
    /// Physical dimension node.
    Dimension,
    /// Physical unit node.
    Unit,
    /// Constant declaration node.
    Const,
    /// Function declaration node.
    Func,
    /// Input root node.
    Input,
    /// Output root node.
    Output,
}

impl StaticDependencyNodeKind {
    /// Return the wire/JSON string name of this node kind.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Type => "type",
            Self::Member => "member",
            Self::Assert => "assert",
            Self::Diagnostic => "diagnostic",
            Self::Dimension => "dimension",
            Self::Unit => "unit",
            Self::Const => "const",
            Self::Func => "func",
            Self::Input => "input",
            Self::Output => "output",
        }
    }
}

/// Node in a compile-time static dependency graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticDependencyNode {
    /// Canonical node identifier (e.g. `Order.total`, `Order#positive`).
    pub id: String,
    /// Declaring module identifier.
    pub module: String,
    /// Node category.
    pub kind: StaticDependencyNodeKind,
    /// Member declaration kind when `kind` is [`StaticDependencyNodeKind::Member`].
    pub member_kind: Option<String>,
    /// Constraint/diagnostic severity when applicable.
    pub severity: Option<IrSeverity>,
}

/// Directed edge in a compile-time static dependency graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticDependencyEdge {
    /// Source node identifier.
    pub from: String,
    /// Target node identifier.
    pub to: String,
    /// Edge relation kind.
    pub via: DependencyEdgeKind,
}

/// Compile-time bidirectional dependency graph across declarations, members, assertions, and refs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticDependencyGraph {
    /// Sorted static nodes.
    pub nodes: Vec<StaticDependencyNode>,
    /// Sorted directed dependency edges.
    pub edges: Vec<StaticDependencyEdge>,
    /// Sorted direct upstream dependencies per node identifier.
    pub forward: BTreeMap<String, Vec<String>>,
    /// Sorted direct downstream dependents per node identifier.
    pub reverse: BTreeMap<String, Vec<String>>,
    /// Sorted transitive upstream closure per node identifier.
    pub forward_transitive: BTreeMap<String, Vec<String>>,
    /// Sorted transitive downstream impact closure per node identifier.
    pub reverse_transitive: BTreeMap<String, Vec<String>>,
}

/// Optional root-stripping descriptor used by single-schema compilers (`__value` -> `$`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StripRootSpec {
    /// Generated wrapper record type name replaced by `$root`.
    pub type_name: Option<String>,
    /// Generated synthetic input name hidden from static dependency graphs.
    pub input_name: Option<String>,
}

/// Query options for [`CompiledModel::deps_of`] and [`CompiledModel::dependents_of`].
#[derive(Debug, Clone, Default)]
pub struct DependencyQueryOptions {
    /// Return full transitive closure instead of direct neighbors only.
    pub transitive: bool,
    /// Optional synthetic wrapper stripping configuration.
    pub strip_root: Option<StripRootSpec>,
}

/// Runtime record instance entry recorded during traced evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeInstanceNode {
    /// Normalized canonical instance path.
    pub path: String,
    /// Optional resolved record type name.
    pub type_name: Option<String>,
    /// Normalized parent instance path when nested.
    pub parent: Option<String>,
}

/// Resolved runtime reference edge recorded during traced evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeRefEdge {
    /// Source instance path.
    pub from: String,
    /// Source member name.
    pub member: String,
    /// Exact slot path (including array indices or map keys) holding the `ref<T>`.
    pub slot_path: String,
    /// Normalized canonical target path.
    pub to: String,
    /// Optional target instance type name.
    pub target_type: Option<String>,
}

/// Per-constraint runtime status and read set recorded during traced validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeConstraintStatus {
    /// Constraint execution key (`assert:<inst>#<name>`).
    pub id: String,
    /// Normalized record instance path.
    pub instance: String,
    /// Optional record type name.
    pub type_name: Option<String>,
    /// Constraint name.
    pub name: String,
    /// Configured severity (`error`, `warn`, or `info`).
    pub severity: IrSeverity,
    /// Execution outcome (`passed`, `failed`, or `skipped`).
    pub status: String,
    /// Normalized sorted dependency keys read by the constraint and its `when` guards.
    pub reads: Vec<String>,
}

/// Options controlling [`CompiledModel::trace_dependencies`].
#[derive(Debug, Clone, Default)]
pub struct TraceOptions {
    /// Synthetic root name stripped to `$` in trace keys and issue paths.
    pub strip_root: Option<String>,
    /// Optional explicit list of output root names (`None` serializes all exported entry outputs).
    pub outputs: Option<Vec<String>>,
}

/// Runtime instance, reference, constraint, and forward/reverse read-graph trace.
#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeDependencyTrace {
    /// `true` when zero error diagnostics occurred.
    pub ok: bool,
    /// Optional typed/decoded root value when attached by a schema wrapper.
    pub value: Option<CoreValue>,
    /// Serialized output JSON documents when evaluation succeeded.
    pub outputs_json: Option<IndexMap<String, String>>,
    /// Decoded lossless output values when evaluation succeeded.
    pub outputs_value: Option<IndexMap<String, CoreValue>>,
    /// Normalized Stage 2 diagnostic issues.
    pub issues: Vec<SchemaIssue>,
    /// Registered record instances sorted by normalized path.
    pub instances: Vec<RuntimeInstanceNode>,
    /// Sorted normalized instance paths grouped by record type name.
    pub instances_by_type: BTreeMap<String, Vec<String>>,
    /// Resolved `ref<T>` edges sorted by `(from, slot_path, to)`.
    pub refs: Vec<RuntimeRefEdge>,
    /// Outbound reference edges grouped by source instance path.
    pub outbound_refs: BTreeMap<String, Vec<RuntimeRefEdge>>,
    /// Inbound reference edges grouped by target path.
    pub inbound_refs: BTreeMap<String, Vec<RuntimeRefEdge>>,
    /// Per-constraint execution status and read sets sorted by `id`.
    pub constraints: Vec<RuntimeConstraintStatus>,
    /// Runtime forward dependency map (`node -> sorted direct reads`).
    pub forward: BTreeMap<String, Vec<String>>,
    /// Runtime reverse dependency map (`dependency -> sorted direct dependents`).
    pub reverse: BTreeMap<String, Vec<String>>,
    /// Transitive forward dependency closure.
    pub forward_transitive: BTreeMap<String, Vec<String>>,
    /// Transitive reverse impact closure.
    pub reverse_transitive: BTreeMap<String, Vec<String>>,
}

/// Normalize an engine/diagnostic path string (optionally stripping a synthetic root to `$`).
pub fn normalize_trace_path(raw_path: &str, strip_root: Option<&str>) -> String {
    if raw_path.is_empty() {
        return String::new();
    }
    match parse_path(raw_path, "$") {
        Ok(segs) => path_str(&segs, strip_root),
        Err(_) => raw_path.to_string(),
    }
}

/// Extract normalized path segments from a raw path string (optionally stripping a synthetic root).
pub fn normalize_path_segments(raw_path: &str, strip_root: Option<&str>) -> Vec<PathSeg> {
    if raw_path.is_empty() {
        return Vec::new();
    }
    match parse_path(raw_path, "$") {
        Ok(segs) => {
            let strip = strip_root
                .and_then(|sr| segs.first().map(|s| seg_text(s) == sr))
                .unwrap_or(false)
                || raw_path.starts_with('$');
            let tail = if strip { &segs[1..] } else { &segs[..] };
            tail.iter()
                .map(|s| match s {
                    Seg::Idx(i) => PathSeg::Index(*i),
                    Seg::Name(n) | Seg::Key(n) => PathSeg::Key(n.to_string()),
                })
                .collect()
        }
        Err(_) => vec![PathSeg::Key(raw_path.to_string())],
    }
}

/// Convert a [`CoreDiagnostic`] into a normalized Stage 2 [`SchemaIssue`].
pub fn core_diag_to_schema_issue(diag: &CoreDiagnostic, strip_root: Option<&str>) -> SchemaIssue {
    let decl_path = normalize_trace_path(&diag.path, strip_root);
    SchemaIssue {
        code: diag.code.clone(),
        id: diag.id.clone(),
        severity: diag.severity,
        message: diag.message.clone(),
        path: normalize_path_segments(&diag.path, strip_root),
        decl_path,
    }
}

#[derive(Clone)]
enum StaticShape {
    Rec(String),
    Ref(Box<StaticShape>),
    Arr(Box<StaticShape>),
    Map(Box<StaticShape>),
    Union(Vec<StaticShape>),
    Unknown,
}

fn elem_shape_of(shape: &StaticShape) -> StaticShape {
    match shape {
        StaticShape::Arr(e) => (**e).clone(),
        StaticShape::Map(v) => (**v).clone(),
        StaticShape::Ref(t) => elem_shape_of(t),
        StaticShape::Union(arms) => {
            let concrete: Vec<StaticShape> = arms
                .iter()
                .map(elem_shape_of)
                .filter(|s| !matches!(s, StaticShape::Unknown))
                .collect();
            match concrete.len() {
                0 => StaticShape::Unknown,
                1 => concrete.into_iter().next().unwrap(),
                _ => StaticShape::Union(concrete),
            }
        }
        _ => StaticShape::Unknown,
    }
}

fn compute_transitive_map(
    keys: &[String],
    direct: &BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for start in keys {
        let mut visited = BTreeSet::new();
        let mut stack: Vec<String> = direct.get(start).cloned().unwrap_or_default();
        while let Some(cur) = stack.pop() {
            if cur == *start || !visited.insert(cur.clone()) {
                continue;
            }
            if let Some(nexts) = direct.get(&cur) {
                for nxt in nexts {
                    if !visited.contains(nxt) {
                        stack.push(nxt.clone());
                    }
                }
            }
        }
        out.insert(start.clone(), visited.into_iter().collect());
    }
    out
}

fn is_higher_order_array_method(name: &str) -> bool {
    matches!(
        name,
        "map"
            | "flatMap"
            | "filter"
            | "all"
            | "any"
            | "sortBy"
            | "countBy"
            | "uniqueBy"
            | "partition"
            | "find"
            | "first"
            | "fold"
            | "reduce"
    )
}

fn std_call_path(fn_expr: &IrExpr) -> Option<Vec<&str>> {
    match fn_expr {
        IrExpr::Name(n) if n == "std" => Some(vec!["std"]),
        IrExpr::Member { x, name, safe } if !*safe => {
            let mut base = std_call_path(x)?;
            base.push(name.as_str());
            Some(base)
        }
        _ => None,
    }
}

struct ScopeNames<'a> {
    mod_id: &'a str,
    type_params: HashSet<String>,
    record_type: Option<String>,
    locals: HashMap<String, StaticShape>,
}

struct StaticDepBuilder<'a> {
    envelope: &'a IrEnvelope,
    strip_root: Option<&'a StripRootSpec>,
    mod_env_by_id: HashMap<String, &'a Rc<Module>>,
    diag_sev: HashMap<String, IrSeverity>,
    dim_decls: HashMap<String, String>,
    unit_decls: HashMap<String, String>,
    type_decls_global: HashMap<String, (&'a str, &'a IrDecl)>,
    func_decls_global: HashMap<String, &'a IrDecl>,
    const_decls_global: HashMap<String, &'a IrDecl>,
    diag_decls_global: HashSet<String>,
    rec_member_decls: HashMap<String, HashMap<String, &'a IrMember>>,
    parent_recs: HashMap<String, BTreeSet<String>>,
    single_roots: Vec<String>,
    nodes_map: BTreeMap<String, StaticDependencyNode>,
    edge_map: BTreeSet<(String, String, DependencyEdgeKind)>,
    member_shape_cache: HashMap<String, StaticShape>,
    member_shape_visiting: HashSet<String>,
}

impl<'a> StaticDepBuilder<'a> {
    fn add_node(&mut self, node: StaticDependencyNode) {
        self.nodes_map.entry(node.id.clone()).or_insert(node);
    }

    fn add_edge(&mut self, from: &str, to: &str, via: DependencyEdgeKind) {
        if !from.is_empty() && !to.is_empty() && from != to {
            self.edge_map
                .insert((from.to_string(), to.to_string(), via));
        }
    }

    fn rename_type(&self, name: &str) -> String {
        if let Some(sr) = self.strip_root {
            if sr.type_name.as_deref() == Some(name) {
                return "$root".to_string();
            }
        }
        name.to_string()
    }

    fn type_node_id(&self, name: &str) -> String {
        format!("type:{}", self.rename_type(name))
    }

    fn ensure_dimension_node(&mut self, dim: &str, fallback_mod: &str) -> String {
        let id = format!("dimension:{dim}");
        let module = self
            .dim_decls
            .get(dim)
            .map(String::as_str)
            .unwrap_or(fallback_mod)
            .to_string();
        self.add_node(StaticDependencyNode {
            id: id.clone(),
            module,
            kind: StaticDependencyNodeKind::Dimension,
            member_kind: None,
            severity: None,
        });
        id
    }

    fn ensure_unit_node(&mut self, unit: &str, fallback_mod: &str) -> String {
        let id = format!("unit:{unit}");
        let module = self
            .unit_decls
            .get(unit)
            .map(String::as_str)
            .unwrap_or(fallback_mod)
            .to_string();
        self.add_node(StaticDependencyNode {
            id: id.clone(),
            module,
            kind: StaticDependencyNodeKind::Unit,
            member_kind: None,
            severity: None,
        });
        id
    }

    fn collect_record_members_of_type(
        &self,
        ty: &'a IrType,
        visited: &mut HashSet<String>,
        out: &mut HashMap<String, &'a IrMember>,
    ) {
        fn collect_list<'m>(list: &'m [IrMember], out: &mut HashMap<String, &'m IrMember>) {
            for mem in list {
                match &mem.body {
                    IrMemberBody::Required { name, .. }
                    | IrMemberBody::Optional { name, .. }
                    | IrMemberBody::Defaulted { name, .. }
                    | IrMemberBody::Derived { name, .. }
                    | IrMemberBody::Hidden { name, .. } => {
                        out.insert(name.clone(), mem);
                    }
                    IrMemberBody::When { body, .. } => collect_list(body, out),
                    IrMemberBody::Context { .. } | IrMemberBody::Assert { .. } => {}
                }
            }
        }
        match ty {
            IrType::Record { members, .. } => collect_list(members, out),
            IrType::Named { name, ext, .. } => {
                if let Some(ex) = ext {
                    if let IrType::Record { members, .. } = &**ex {
                        if !visited.contains(name) {
                            if let Some((_, base_decl)) = self.type_decls_global.get(name) {
                                visited.insert(name.clone());
                                if let IrDeclBody::Type { ty: base_ty, .. } = &base_decl.body {
                                    self.collect_record_members_of_type(base_ty, visited, out);
                                }
                            }
                        }
                        collect_list(members, out);
                    }
                } else if !visited.contains(name) {
                    if let Some((_, base_decl)) = self.type_decls_global.get(name) {
                        visited.insert(name.clone());
                        if let IrDeclBody::Type { ty: base_ty, .. } = &base_decl.body {
                            self.collect_record_members_of_type(base_ty, visited, out);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn shape_of_type(&self, ty: &IrType, params: &HashSet<String>) -> StaticShape {
        match ty {
            IrType::Named {
                name, args, ext, ..
            } => {
                if params.contains(name) {
                    return StaticShape::Unknown;
                }
                if name == "ref" && args.len() == 1 {
                    return StaticShape::Ref(Box::new(self.shape_of_type(&args[0], params)));
                }
                if name == "quantity" {
                    return StaticShape::Unknown;
                }
                if ext
                    .as_ref()
                    .is_some_and(|e| matches!(&**e, IrType::Record { .. }))
                {
                    return StaticShape::Rec(name.clone());
                }
                let Some((_, td)) = self.type_decls_global.get(name) else {
                    return StaticShape::Unknown;
                };
                let IrDeclBody::Type {
                    params: td_params,
                    ty: td_ty,
                    ..
                } = &td.body
                else {
                    return StaticShape::Unknown;
                };
                if matches!(td_ty, IrType::Record { .. })
                    || matches!(td_ty, IrType::Named { ext: Some(_), .. })
                {
                    return StaticShape::Rec(name.clone());
                }
                let mut next_params = params.clone();
                for p in td_params {
                    next_params.insert(p.name.clone());
                }
                self.shape_of_type(td_ty, &next_params)
            }
            IrType::Array { elem, .. } => {
                StaticShape::Arr(Box::new(self.shape_of_type(elem, params)))
            }
            IrType::Map { val, .. } => StaticShape::Map(Box::new(self.shape_of_type(val, params))),
            IrType::Union(arms) => {
                let concrete: Vec<StaticShape> = arms
                    .iter()
                    .map(|a| self.shape_of_type(a, params))
                    .filter(|s| !matches!(s, StaticShape::Unknown))
                    .collect();
                match concrete.len() {
                    0 => StaticShape::Unknown,
                    1 => concrete.into_iter().next().unwrap(),
                    _ => StaticShape::Union(concrete),
                }
            }
            IrType::Isect(arms) => {
                for a in arms {
                    let s = self.shape_of_type(a, params);
                    if !matches!(s, StaticShape::Unknown) {
                        return s;
                    }
                }
                StaticShape::Unknown
            }
            _ => StaticShape::Unknown,
        }
    }

    fn member_owner_type(&self, rec_name: &str, member_name: &str) -> String {
        fn has_own(list: &[IrMember], member_name: &str) -> bool {
            list.iter().any(|mem| match &mem.body {
                IrMemberBody::When { body, .. } => has_own(body, member_name),
                IrMemberBody::Required { name, .. }
                | IrMemberBody::Optional { name, .. }
                | IrMemberBody::Defaulted { name, .. }
                | IrMemberBody::Derived { name, .. }
                | IrMemberBody::Hidden { name, .. } => name == member_name,
                IrMemberBody::Context { .. } | IrMemberBody::Assert { .. } => false,
            })
        }
        let Some((_, td)) = self.type_decls_global.get(rec_name) else {
            return self.rename_type(rec_name);
        };
        let IrDeclBody::Type { ty, .. } = &td.body else {
            return self.rename_type(rec_name);
        };
        let own_list: &[IrMember] = match ty {
            IrType::Record { members, .. } => members,
            IrType::Named { ext: Some(ex), .. } => match &**ex {
                IrType::Record { members, .. } => members,
                _ => &[],
            },
            _ => &[],
        };
        if has_own(own_list, member_name) {
            return self.rename_type(rec_name);
        }
        if let IrType::Named {
            name,
            ext: Some(ex),
            ..
        } = ty
        {
            if matches!(&**ex, IrType::Record { .. }) {
                return self.member_owner_type(name, member_name);
            }
        }
        self.rename_type(rec_name)
    }

    fn resolve_const_bound(&mut self, bound: Option<&IrBound>, from_id: &str, mod_id: &str) {
        let Some(IrBound::Const(name)) = bound else {
            return;
        };
        if self.const_decls_global.contains_key(name) {
            self.add_edge(from_id, &format!("const:{name}"), DependencyEdgeKind::Bound);
        } else if let Some(lm) = self.mod_env_by_id.get(mod_id) {
            let imp_name = lm.env.imports.borrow().get(name).map(|e| e.name.clone());
            if let Some(iname) = imp_name {
                if self.const_decls_global.contains_key(&iname) {
                    self.add_edge(
                        from_id,
                        &format!("const:{iname}"),
                        DependencyEdgeKind::Bound,
                    );
                }
            }
        }
    }

    fn walk_type_edges(
        &mut self,
        ty: &IrType,
        from_id: &str,
        sc: &ScopeNames<'a>,
        via_kind: DependencyEdgeKind,
    ) {
        match ty {
            IrType::Range { lo, hi, .. } => {
                self.resolve_const_bound(Some(lo), from_id, sc.mod_id);
                self.resolve_const_bound(Some(hi), from_id, sc.mod_id);
            }
            IrType::Array { elem, lo, hi, .. } => {
                self.resolve_const_bound(lo.as_ref(), from_id, sc.mod_id);
                self.resolve_const_bound(hi.as_ref(), from_id, sc.mod_id);
                self.walk_type_edges(elem, from_id, sc, via_kind);
            }
            IrType::Map { key, val } => {
                self.walk_type_edges(key, from_id, sc, via_kind);
                self.walk_type_edges(val, from_id, sc, via_kind);
            }
            IrType::Union(arms) | IrType::Isect(arms) => {
                for a in arms {
                    self.walk_type_edges(a, from_id, sc, via_kind);
                }
            }
            IrType::Func { params, ret } => {
                for p in params {
                    self.walk_type_edges(p, from_id, sc, via_kind);
                }
                self.walk_type_edges(ret, from_id, sc, via_kind);
            }
            IrType::Record { members, .. } => {
                for mem in members {
                    let mty = match &mem.body {
                        IrMemberBody::Required { ty, .. }
                        | IrMemberBody::Optional { ty, .. }
                        | IrMemberBody::Defaulted { ty, .. } => Some(ty),
                        IrMemberBody::Derived { ty, .. } | IrMemberBody::Hidden { ty, .. } => {
                            ty.as_ref()
                        }
                        _ => None,
                    };
                    if let Some(t) = mty {
                        self.walk_type_edges(t, from_id, sc, via_kind);
                    }
                }
            }
            IrType::Named {
                name,
                args,
                preds,
                ext,
            } => {
                if sc.type_params.contains(name) {
                    return;
                }
                if name == "ref" {
                    for a in args {
                        self.walk_type_edges(a, from_id, sc, DependencyEdgeKind::Ref);
                    }
                } else if name == "quantity" {
                    if let Some(IrType::Named { name: dim_name, .. }) = args.first() {
                        let dim_id = self.ensure_dimension_node(dim_name, sc.mod_id);
                        self.add_edge(from_id, &dim_id, DependencyEdgeKind::Bound);
                    }
                } else {
                    if self.type_decls_global.contains_key(name) {
                        let tid = self.type_node_id(name);
                        self.add_edge(from_id, &tid, via_kind);
                    } else if let Some(lm) = self.mod_env_by_id.get(sc.mod_id) {
                        let imp_name = lm.env.imports.borrow().get(name).map(|e| e.name.clone());
                        if let Some(iname) = imp_name {
                            if self.type_decls_global.contains_key(&iname) {
                                let tid = self.type_node_id(&iname);
                                self.add_edge(from_id, &tid, via_kind);
                            }
                        }
                    }
                    for a in args {
                        self.walk_type_edges(a, from_id, sc, via_kind);
                    }
                }
                for p in preds {
                    self.walk_expr(p, from_id, sc, DependencyEdgeKind::Member);
                }
                if let Some(ex) = ext {
                    self.walk_type_edges(ex, from_id, sc, via_kind);
                }
            }
            IrType::Prim(_) | IrType::Lit(_) | IrType::Pattern(_) => {}
        }
    }

    fn get_member_shape(
        &mut self,
        rec_name: &str,
        mem_name: &str,
        sc: &ScopeNames<'a>,
    ) -> StaticShape {
        let key = format!("{rec_name}.{mem_name}");
        if let Some(hit) = self.member_shape_cache.get(&key) {
            return hit.clone();
        }
        let Some(&mem) = self
            .rec_member_decls
            .get(rec_name)
            .and_then(|m| m.get(mem_name))
        else {
            return StaticShape::Unknown;
        };
        let (mty, mexpr) = match &mem.body {
            IrMemberBody::Required { ty, .. } | IrMemberBody::Optional { ty, .. } => {
                (Some(ty), None)
            }
            IrMemberBody::Defaulted { ty, expr, .. } => (Some(ty), Some(expr)),
            IrMemberBody::Derived { ty, expr, .. } | IrMemberBody::Hidden { ty, expr, .. } => {
                (ty.as_ref(), Some(expr))
            }
            _ => (None, None),
        };
        if let Some(ty) = mty {
            let sh = self.shape_of_type(ty, &sc.type_params);
            self.member_shape_cache.insert(key, sh.clone());
            return sh;
        }
        if let Some(expr) = mexpr {
            if !self.member_shape_visiting.contains(&key) {
                self.member_shape_visiting.insert(key.clone());
                let sub_sc = ScopeNames {
                    mod_id: sc.mod_id,
                    type_params: sc.type_params.clone(),
                    record_type: Some(rec_name.to_string()),
                    locals: HashMap::new(),
                };
                let sh = self.walk_expr(expr, "", &sub_sc, DependencyEdgeKind::Member);
                self.member_shape_visiting.remove(&key);
                self.member_shape_cache.insert(key, sh.clone());
                return sh;
            }
        }
        StaticShape::Unknown
    }

    fn emit_member_read(
        &mut self,
        from_id: &str,
        target_shape: &StaticShape,
        member_name: &str,
        sc: &ScopeNames<'a>,
        through_ref: bool,
        member_via: DependencyEdgeKind,
    ) -> StaticShape {
        let via = if member_via == DependencyEdgeKind::When {
            DependencyEdgeKind::When
        } else if through_ref {
            DependencyEdgeKind::Ref
        } else {
            member_via
        };
        match target_shape {
            StaticShape::Ref(inner) => {
                self.emit_member_read(from_id, inner, member_name, sc, true, member_via)
            }
            StaticShape::Rec(rname) => {
                if self
                    .rec_member_decls
                    .get(rname)
                    .is_some_and(|m| m.contains_key(member_name))
                {
                    if !from_id.is_empty() {
                        let owner = self.member_owner_type(rname, member_name);
                        self.add_edge(from_id, &format!("{owner}.{member_name}"), via);
                    }
                    self.get_member_shape(rname, member_name, sc)
                } else {
                    StaticShape::Unknown
                }
            }
            StaticShape::Union(arms) => {
                let concrete: Vec<StaticShape> = arms
                    .iter()
                    .map(|a| {
                        self.emit_member_read(from_id, a, member_name, sc, through_ref, member_via)
                    })
                    .filter(|s| !matches!(s, StaticShape::Unknown))
                    .collect();
                match concrete.len() {
                    0 => StaticShape::Unknown,
                    1 => concrete.into_iter().next().unwrap(),
                    _ => StaticShape::Union(concrete),
                }
            }
            _ => StaticShape::Unknown,
        }
    }

    fn walk_expr(
        &mut self,
        expr: &IrExpr,
        from_id: &str,
        sc: &ScopeNames<'a>,
        member_via: DependencyEdgeKind,
    ) -> StaticShape {
        match expr {
            IrExpr::Lit(_) | IrExpr::Pattern(_) => StaticShape::Unknown,
            IrExpr::Quantity { unit, .. } => {
                if !from_id.is_empty() && self.unit_decls.contains_key(unit) {
                    let uid = self.ensure_unit_node(unit, sc.mod_id);
                    self.add_edge(from_id, &uid, DependencyEdgeKind::Bound);
                }
                StaticShape::Unknown
            }
            IrExpr::Template(parts) => {
                for p in parts {
                    if let IrTemplatePart::Expr(ex) = p {
                        self.walk_expr(ex, from_id, sc, member_via);
                    }
                }
                StaticShape::Unknown
            }
            IrExpr::Name(name) => {
                if name == "std" {
                    return StaticShape::Unknown;
                }
                if let Some(sh) = sc.locals.get(name) {
                    return sh.clone();
                }
                if let Some(rtype) = &sc.record_type {
                    if self
                        .rec_member_decls
                        .get(rtype)
                        .is_some_and(|m| m.contains_key(name))
                    {
                        if !from_id.is_empty() {
                            let owner = self.member_owner_type(rtype, name);
                            self.add_edge(from_id, &format!("{owner}.{name}"), member_via);
                        }
                        return self.get_member_shape(rtype, name, sc);
                    }
                }
                let imp_name = self
                    .mod_env_by_id
                    .get(sc.mod_id)
                    .and_then(|lm| lm.env.imports.borrow().get(name).map(|e| e.name.clone()));
                let resolved_name = imp_name.as_deref().unwrap_or(name.as_str());
                if let Some(cdecl) = self.const_decls_global.get(resolved_name).copied() {
                    if !from_id.is_empty() {
                        let via = if member_via == DependencyEdgeKind::When {
                            DependencyEdgeKind::When
                        } else {
                            DependencyEdgeKind::Const
                        };
                        self.add_edge(from_id, &format!("const:{resolved_name}"), via);
                    }
                    if let IrDeclBody::Const { ty: Some(t), .. } = &cdecl.body {
                        return self.shape_of_type(t, &HashSet::new());
                    }
                    return StaticShape::Unknown;
                }
                if let Some(fdecl) = self.func_decls_global.get(resolved_name).copied() {
                    if !from_id.is_empty() {
                        let via = if member_via == DependencyEdgeKind::When {
                            DependencyEdgeKind::When
                        } else {
                            DependencyEdgeKind::Func
                        };
                        self.add_edge(from_id, &format!("func:{resolved_name}"), via);
                    }
                    if let IrDeclBody::Func { ret: Some(r), .. } = &fdecl.body {
                        return self.shape_of_type(r, &HashSet::new());
                    }
                    return StaticShape::Unknown;
                }
                let has_input = self
                    .mod_env_by_id
                    .get(sc.mod_id)
                    .is_some_and(|lm| lm.env.inputs.borrow().contains_key(resolved_name))
                    || self.envelope.modules.iter().any(|m| {
                        m.declarations.iter().any(|d| {
                            matches!(&d.body, IrDeclBody::Input { name: n, .. } if n == resolved_name)
                        })
                    });
                if has_input {
                    if !from_id.is_empty()
                        && self.strip_root.and_then(|sr| sr.input_name.as_deref())
                            != Some(resolved_name)
                    {
                        let via = if member_via == DependencyEdgeKind::When {
                            DependencyEdgeKind::When
                        } else {
                            DependencyEdgeKind::Root
                        };
                        self.add_edge(from_id, &format!("input:{resolved_name}"), via);
                    }
                    for m in &self.envelope.modules {
                        for d in &m.declarations {
                            if let IrDeclBody::Input { name: n, ty, .. } = &d.body {
                                if n == resolved_name {
                                    return self.shape_of_type(ty, &HashSet::new());
                                }
                            }
                        }
                    }
                }
                for m in &self.envelope.modules {
                    for d in &m.declarations {
                        if let IrDeclBody::Output { name: n, ty, .. } = &d.body {
                            if n == resolved_name {
                                if !from_id.is_empty() {
                                    let via = if member_via == DependencyEdgeKind::When {
                                        DependencyEdgeKind::When
                                    } else {
                                        DependencyEdgeKind::Root
                                    };
                                    self.add_edge(from_id, &format!("output:{resolved_name}"), via);
                                }
                                return self.shape_of_type(ty, &HashSet::new());
                            }
                        }
                    }
                }
                StaticShape::Unknown
            }
            IrExpr::Ctx(name) => {
                let via = if member_via == DependencyEdgeKind::When {
                    DependencyEdgeKind::When
                } else {
                    DependencyEdgeKind::Context
                };
                if name == "$this" {
                    if let Some(rtype) = &sc.record_type {
                        if !from_id.is_empty() {
                            let tid = self.type_node_id(rtype);
                            self.add_edge(from_id, &tid, via);
                        }
                        return StaticShape::Rec(rtype.clone());
                    }
                }
                if name == "$parent" {
                    if let Some(rtype) = &sc.record_type {
                        let parents: Vec<String> = self
                            .parent_recs
                            .get(rtype)
                            .map(|s| s.iter().cloned().collect())
                            .unwrap_or_default();
                        if parents.len() == 1 {
                            if !from_id.is_empty() {
                                let tid = self.type_node_id(&parents[0]);
                                self.add_edge(from_id, &tid, via);
                            }
                            return StaticShape::Rec(parents[0].clone());
                        }
                        if parents.len() > 1 {
                            if !from_id.is_empty() {
                                for p in &parents {
                                    let tid = self.type_node_id(p);
                                    self.add_edge(from_id, &tid, via);
                                }
                            }
                            return StaticShape::Union(
                                parents.into_iter().map(StaticShape::Rec).collect(),
                            );
                        }
                        if !from_id.is_empty() {
                            let tid = self.type_node_id(rtype);
                            self.add_edge(from_id, &tid, via);
                        }
                        return StaticShape::Unknown;
                    }
                }
                if name == "$root" {
                    if let Some(tname) = self.strip_root.and_then(|sr| sr.type_name.as_deref()) {
                        if self.type_decls_global.contains_key(tname) {
                            if !from_id.is_empty() {
                                let tid = self.type_node_id(tname);
                                self.add_edge(from_id, &tid, via);
                            }
                            return StaticShape::Rec(tname.to_string());
                        }
                    }
                    if self.single_roots.len() == 1 && !from_id.is_empty() {
                        let sr_id = self.single_roots[0].clone();
                        self.add_edge(from_id, &sr_id, via);
                    }
                }
                StaticShape::Unknown
            }
            IrExpr::Referrers { ty, member } => {
                let imp_name = self
                    .mod_env_by_id
                    .get(sc.mod_id)
                    .and_then(|lm| lm.env.imports.borrow().get(ty).map(|e| e.name.clone()));
                let target_type = imp_name.unwrap_or_else(|| ty.clone());
                if !from_id.is_empty() {
                    let via = if member_via == DependencyEdgeKind::When {
                        DependencyEdgeKind::When
                    } else {
                        DependencyEdgeKind::Referrers
                    };
                    if self
                        .rec_member_decls
                        .get(&target_type)
                        .is_some_and(|m| m.contains_key(member))
                    {
                        let owner = self.member_owner_type(&target_type, member);
                        self.add_edge(from_id, &format!("{owner}.{member}"), via);
                    } else if self.type_decls_global.contains_key(&target_type) {
                        let tid = self.type_node_id(&target_type);
                        self.add_edge(from_id, &tid, via);
                    }
                }
                StaticShape::Arr(Box::new(StaticShape::Ref(Box::new(StaticShape::Rec(
                    target_type,
                )))))
            }
            IrExpr::Obj(entries) => {
                for en in entries {
                    match en {
                        IrObjEntry::Kv { val, .. } => {
                            self.walk_expr(val, from_id, sc, member_via);
                        }
                        IrObjEntry::Spread(ex) => {
                            self.walk_expr(ex, from_id, sc, member_via);
                        }
                    }
                }
                StaticShape::Unknown
            }
            IrExpr::Arr(items) => {
                let mut concrete = Vec::new();
                for it in items {
                    let sh = self.walk_expr(&it.expr, from_id, sc, member_via);
                    let eff = if it.spread { elem_shape_of(&sh) } else { sh };
                    if !matches!(eff, StaticShape::Unknown) {
                        concrete.push(eff);
                    }
                }
                let elem = match concrete.len() {
                    0 => StaticShape::Unknown,
                    1 => concrete.into_iter().next().unwrap(),
                    _ => StaticShape::Union(concrete),
                };
                StaticShape::Arr(Box::new(elem))
            }
            IrExpr::Comp { head, clauses } => {
                let mut sc2 = ScopeNames {
                    mod_id: sc.mod_id,
                    type_params: sc.type_params.clone(),
                    record_type: sc.record_type.clone(),
                    locals: sc.locals.clone(),
                };
                for cl in clauses {
                    let iter_sh = self.walk_expr(&cl.iter, from_id, &sc2, member_via);
                    sc2.locals.insert(cl.v.clone(), elem_shape_of(&iter_sh));
                    for f in &cl.filters {
                        self.walk_expr(f, from_id, &sc2, member_via);
                    }
                }
                let hsh = self.walk_expr(head, from_id, &sc2, member_via);
                StaticShape::Arr(Box::new(hsh))
            }
            IrExpr::MapComp { key, val, clauses } => {
                let mut sc2 = ScopeNames {
                    mod_id: sc.mod_id,
                    type_params: sc.type_params.clone(),
                    record_type: sc.record_type.clone(),
                    locals: sc.locals.clone(),
                };
                for cl in clauses {
                    let iter_sh = self.walk_expr(&cl.iter, from_id, &sc2, member_via);
                    sc2.locals.insert(cl.v.clone(), elem_shape_of(&iter_sh));
                    for f in &cl.filters {
                        self.walk_expr(f, from_id, &sc2, member_via);
                    }
                }
                self.walk_expr(key, from_id, &sc2, member_via);
                let vsh = self.walk_expr(val, from_id, &sc2, member_via);
                StaticShape::Map(Box::new(vsh))
            }
            IrExpr::Bin { op, l, r } => {
                let ls = self.walk_expr(l, from_id, sc, member_via);
                self.walk_expr(r, from_id, sc, member_via);
                if op == "??" {
                    ls
                } else {
                    StaticShape::Unknown
                }
            }
            IrExpr::Un { x, .. } => self.walk_expr(x, from_id, sc, member_via),
            IrExpr::If { c, t, f } => {
                self.walk_expr(c, from_id, sc, member_via);
                let ts = self.walk_expr(t, from_id, sc, member_via);
                let fs = self.walk_expr(f, from_id, sc, member_via);
                if matches!(ts, StaticShape::Unknown) {
                    fs
                } else {
                    ts
                }
            }
            IrExpr::Lambda { params, body } => {
                let mut l2 = sc.locals.clone();
                for p in params {
                    l2.insert(p.clone(), StaticShape::Unknown);
                }
                let sc2 = ScopeNames {
                    mod_id: sc.mod_id,
                    type_params: sc.type_params.clone(),
                    record_type: sc.record_type.clone(),
                    locals: l2,
                };
                self.walk_expr(body, from_id, &sc2, member_via);
                StaticShape::Unknown
            }
            IrExpr::Call { fun, args } => {
                let sp = std_call_path(fun);
                if let Some(parts) = sp {
                    if parts.len() == 3
                        && parts[1] == "array"
                        && is_higher_order_array_method(parts[2])
                    {
                        let m_name = parts[2];
                        let iter_sh = args
                            .first()
                            .map(|a| self.walk_expr(a, from_id, sc, member_via))
                            .unwrap_or(StaticShape::Unknown);
                        let elem = elem_shape_of(&iter_sh);
                        if m_name == "fold" || m_name == "reduce" {
                            if let Some(init) = args.get(1) {
                                self.walk_expr(init, from_id, sc, member_via);
                            }
                            if let Some(cb) = args.get(2) {
                                if let IrExpr::Lambda { params, body } = cb {
                                    let mut l2 = sc.locals.clone();
                                    if let Some(p0) = params.first() {
                                        l2.insert(p0.clone(), StaticShape::Unknown);
                                    }
                                    if let Some(p1) = params.get(1) {
                                        l2.insert(p1.clone(), elem);
                                    }
                                    let sc2 = ScopeNames {
                                        mod_id: sc.mod_id,
                                        type_params: sc.type_params.clone(),
                                        record_type: sc.record_type.clone(),
                                        locals: l2,
                                    };
                                    self.walk_expr(body, from_id, &sc2, member_via);
                                } else {
                                    self.walk_expr(cb, from_id, sc, member_via);
                                }
                            }
                            return StaticShape::Unknown;
                        }
                        let mut body_shape = StaticShape::Unknown;
                        if let Some(cb) = args.get(1) {
                            if let IrExpr::Lambda { params, body } = cb {
                                let mut l2 = sc.locals.clone();
                                if let Some(p0) = params.first() {
                                    l2.insert(p0.clone(), elem.clone());
                                }
                                let sc2 = ScopeNames {
                                    mod_id: sc.mod_id,
                                    type_params: sc.type_params.clone(),
                                    record_type: sc.record_type.clone(),
                                    locals: l2,
                                };
                                body_shape = self.walk_expr(body, from_id, &sc2, member_via);
                            } else {
                                self.walk_expr(cb, from_id, sc, member_via);
                            }
                        }
                        for extra in args.iter().skip(2) {
                            self.walk_expr(extra, from_id, sc, member_via);
                        }
                        return match m_name {
                            "filter" | "sortBy" => StaticShape::Arr(Box::new(elem)),
                            "map" => StaticShape::Arr(Box::new(body_shape)),
                            "flatMap" => StaticShape::Arr(Box::new(elem_shape_of(&body_shape))),
                            "find" | "first" => elem,
                            _ => StaticShape::Unknown,
                        };
                    }
                }
                self.walk_expr(fun, from_id, sc, member_via);
                for a in args {
                    self.walk_expr(a, from_id, sc, member_via);
                }
                StaticShape::Unknown
            }
            IrExpr::Member { x, name, .. } => {
                if let IrExpr::Name(ns_name) = &**x {
                    let exp_name = self.mod_env_by_id.get(sc.mod_id).and_then(|lm| {
                        lm.env
                            .namespaces
                            .borrow()
                            .get(ns_name)
                            .and_then(|ns| ns.1.borrow().get(name).map(|exp| exp.name.clone()))
                    });
                    if let Some(ename) = exp_name {
                        if let Some(cdecl) = self.const_decls_global.get(&ename).copied() {
                            if !from_id.is_empty() {
                                let via = if member_via == DependencyEdgeKind::When {
                                    DependencyEdgeKind::When
                                } else {
                                    DependencyEdgeKind::Const
                                };
                                self.add_edge(from_id, &format!("const:{ename}"), via);
                            }
                            if let IrDeclBody::Const { ty: Some(t), .. } = &cdecl.body {
                                return self.shape_of_type(t, &HashSet::new());
                            }
                        }
                        if let Some(fdecl) = self.func_decls_global.get(&ename).copied() {
                            if !from_id.is_empty() {
                                let via = if member_via == DependencyEdgeKind::When {
                                    DependencyEdgeKind::When
                                } else {
                                    DependencyEdgeKind::Func
                                };
                                self.add_edge(from_id, &format!("func:{ename}"), via);
                            }
                            if let IrDeclBody::Func { ret: Some(r), .. } = &fdecl.body {
                                return self.shape_of_type(r, &HashSet::new());
                            }
                        }
                        return StaticShape::Unknown;
                    }
                }
                let target = self.walk_expr(x, from_id, sc, member_via);
                self.emit_member_read(from_id, &target, name, sc, false, member_via)
            }
            IrExpr::Index { x, i } => {
                let target = self.walk_expr(x, from_id, sc, member_via);
                self.walk_expr(i, from_id, sc, member_via);
                elem_shape_of(&target)
            }
            IrExpr::With { base, patch } => {
                let b = self.walk_expr(base, from_id, sc, member_via);
                self.walk_expr(patch, from_id, sc, member_via);
                b
            }
            IrExpr::Match { subject, arms } => {
                let subj = self.walk_expr(subject, from_id, sc, member_via);
                let mut concrete = Vec::new();
                for arm in arms {
                    let mut arm_var_sh = subj.clone();
                    if let Some(t) = &arm.ty {
                        if !from_id.is_empty() {
                            self.walk_type_edges(t, from_id, sc, DependencyEdgeKind::Type);
                        }
                        arm_var_sh = self.shape_of_type(t, &sc.type_params);
                    }
                    let mut l2 = sc.locals.clone();
                    l2.insert(arm.v.clone(), arm_var_sh);
                    let sc2 = ScopeNames {
                        mod_id: sc.mod_id,
                        type_params: sc.type_params.clone(),
                        record_type: sc.record_type.clone(),
                        locals: l2,
                    };
                    let bsh = self.walk_expr(&arm.body, from_id, &sc2, member_via);
                    if !matches!(bsh, StaticShape::Unknown) {
                        concrete.push(bsh);
                    }
                }
                match concrete.len() {
                    0 => StaticShape::Unknown,
                    1 => concrete.into_iter().next().unwrap(),
                    _ => StaticShape::Union(concrete),
                }
            }
        }
    }

    fn walk_record_decl_members(
        &mut self,
        list: &[IrMember],
        rec_name: &str,
        sc: &ScopeNames<'a>,
        guards: &[&IrExpr],
    ) {
        let t_label = self.rename_type(rec_name);
        for mem in list {
            match &mem.body {
                IrMemberBody::Required { name, ty } => {
                    let mem_id = format!("{t_label}.{name}");
                    self.add_node(StaticDependencyNode {
                        id: mem_id.clone(),
                        module: sc.mod_id.to_string(),
                        kind: StaticDependencyNodeKind::Member,
                        member_kind: Some("required".into()),
                        severity: None,
                    });
                    for g in guards {
                        self.walk_expr(g, &mem_id, sc, DependencyEdgeKind::When);
                    }
                    self.walk_type_edges(ty, &mem_id, sc, DependencyEdgeKind::Type);
                }
                IrMemberBody::Optional { name, ty } => {
                    let mem_id = format!("{t_label}.{name}");
                    self.add_node(StaticDependencyNode {
                        id: mem_id.clone(),
                        module: sc.mod_id.to_string(),
                        kind: StaticDependencyNodeKind::Member,
                        member_kind: Some("optional".into()),
                        severity: None,
                    });
                    for g in guards {
                        self.walk_expr(g, &mem_id, sc, DependencyEdgeKind::When);
                    }
                    self.walk_type_edges(ty, &mem_id, sc, DependencyEdgeKind::Type);
                }
                IrMemberBody::Defaulted { name, ty, expr } => {
                    let mem_id = format!("{t_label}.{name}");
                    self.add_node(StaticDependencyNode {
                        id: mem_id.clone(),
                        module: sc.mod_id.to_string(),
                        kind: StaticDependencyNodeKind::Member,
                        member_kind: Some("defaulted".into()),
                        severity: None,
                    });
                    for g in guards {
                        self.walk_expr(g, &mem_id, sc, DependencyEdgeKind::When);
                    }
                    self.walk_type_edges(ty, &mem_id, sc, DependencyEdgeKind::Type);
                    self.walk_expr(expr, &mem_id, sc, DependencyEdgeKind::Member);
                }
                IrMemberBody::Derived { name, ty, expr } => {
                    let mem_id = format!("{t_label}.{name}");
                    self.add_node(StaticDependencyNode {
                        id: mem_id.clone(),
                        module: sc.mod_id.to_string(),
                        kind: StaticDependencyNodeKind::Member,
                        member_kind: Some("derived".into()),
                        severity: None,
                    });
                    for g in guards {
                        self.walk_expr(g, &mem_id, sc, DependencyEdgeKind::When);
                    }
                    if let Some(t) = ty {
                        self.walk_type_edges(t, &mem_id, sc, DependencyEdgeKind::Type);
                    }
                    self.walk_expr(expr, &mem_id, sc, DependencyEdgeKind::Member);
                }
                IrMemberBody::Hidden { name, ty, expr } => {
                    let mem_id = format!("{t_label}.{name}");
                    self.add_node(StaticDependencyNode {
                        id: mem_id.clone(),
                        module: sc.mod_id.to_string(),
                        kind: StaticDependencyNodeKind::Member,
                        member_kind: Some("hidden".into()),
                        severity: None,
                    });
                    for g in guards {
                        self.walk_expr(g, &mem_id, sc, DependencyEdgeKind::When);
                    }
                    if let Some(t) = ty {
                        self.walk_type_edges(t, &mem_id, sc, DependencyEdgeKind::Type);
                    }
                    self.walk_expr(expr, &mem_id, sc, DependencyEdgeKind::Member);
                }
                IrMemberBody::Assert { name, cond, tail } => {
                    let sev = match tail {
                        None => IrSeverity::Error,
                        Some(IrElseTail::Inline { severity, .. }) => *severity,
                        Some(IrElseTail::Ref { name: rname, .. }) => self
                            .diag_sev
                            .get(rname)
                            .copied()
                            .unwrap_or(IrSeverity::Error),
                    };
                    let assert_id = format!("{t_label}#{name}");
                    self.add_node(StaticDependencyNode {
                        id: assert_id.clone(),
                        module: sc.mod_id.to_string(),
                        kind: StaticDependencyNodeKind::Assert,
                        member_kind: None,
                        severity: Some(sev),
                    });
                    for g in guards {
                        self.walk_expr(g, &assert_id, sc, DependencyEdgeKind::When);
                    }
                    self.walk_expr(cond, &assert_id, sc, DependencyEdgeKind::Member);
                    match tail {
                        Some(IrElseTail::Inline { template, .. }) => {
                            for p in template {
                                if let IrTemplatePart::Expr(ex) = p {
                                    self.walk_expr(ex, &assert_id, sc, DependencyEdgeKind::Member);
                                }
                            }
                        }
                        Some(IrElseTail::Ref { name: rname, args }) => {
                            if self.diag_decls_global.contains(rname) {
                                self.add_edge(
                                    &assert_id,
                                    &format!("diagnostic:{rname}"),
                                    DependencyEdgeKind::Diagnostic,
                                );
                            }
                            for a in args {
                                self.walk_expr(a, &assert_id, sc, DependencyEdgeKind::Member);
                            }
                        }
                        None => {}
                    }
                }
                IrMemberBody::When { cond, body } => {
                    let mut next_guards = guards.to_vec();
                    next_guards.push(cond);
                    self.walk_record_decl_members(body, rec_name, sc, &next_guards);
                }
                IrMemberBody::Context { .. } => {}
            }
        }
    }

    fn walk_else_tail(&mut self, tail: Option<&IrElseTail>, from_id: &str, sc: &ScopeNames<'a>) {
        match tail {
            Some(IrElseTail::Inline { template, .. }) => {
                for p in template {
                    if let IrTemplatePart::Expr(ex) = p {
                        self.walk_expr(ex, from_id, sc, DependencyEdgeKind::Member);
                    }
                }
            }
            Some(IrElseTail::Ref { name, args }) => {
                if self.diag_decls_global.contains(name) {
                    self.add_edge(
                        from_id,
                        &format!("diagnostic:{name}"),
                        DependencyEdgeKind::Diagnostic,
                    );
                }
                for a in args {
                    self.walk_expr(a, from_id, sc, DependencyEdgeKind::Member);
                }
            }
            None => {}
        }
    }
}

fn build_static_dependency_graph(
    envelope: &IrEnvelope,
    linked_modules: &[Rc<Module>],
    strip_root: Option<&StripRootSpec>,
) -> StaticDependencyGraph {
    let mut mod_env_by_id = HashMap::new();
    for lm in linked_modules {
        mod_env_by_id.insert(lm.path.to_string_lossy().into_owned(), lm);
    }

    let mut b = StaticDepBuilder {
        envelope,
        strip_root,
        mod_env_by_id,
        diag_sev: HashMap::new(),
        dim_decls: HashMap::new(),
        unit_decls: HashMap::new(),
        type_decls_global: HashMap::new(),
        func_decls_global: HashMap::new(),
        const_decls_global: HashMap::new(),
        diag_decls_global: HashSet::new(),
        rec_member_decls: HashMap::new(),
        parent_recs: HashMap::new(),
        single_roots: Vec::new(),
        nodes_map: BTreeMap::new(),
        edge_map: BTreeSet::new(),
        member_shape_cache: HashMap::new(),
        member_shape_visiting: HashSet::new(),
    };

    for m in &envelope.modules {
        for decl in &m.declarations {
            match &decl.body {
                IrDeclBody::Diagnostic { name, severity, .. } => {
                    b.diag_sev.insert(name.clone(), *severity);
                    b.diag_decls_global.insert(name.clone());
                    b.add_node(StaticDependencyNode {
                        id: format!("diagnostic:{name}"),
                        module: m.id.clone(),
                        kind: StaticDependencyNodeKind::Diagnostic,
                        member_kind: None,
                        severity: Some(*severity),
                    });
                }
                IrDeclBody::Dimension { name, .. } => {
                    b.dim_decls.insert(name.clone(), m.id.clone());
                    b.add_node(StaticDependencyNode {
                        id: format!("dimension:{name}"),
                        module: m.id.clone(),
                        kind: StaticDependencyNodeKind::Dimension,
                        member_kind: None,
                        severity: None,
                    });
                }
                IrDeclBody::Unit { name, .. } => {
                    b.unit_decls.insert(name.clone(), m.id.clone());
                    b.add_node(StaticDependencyNode {
                        id: format!("unit:{name}"),
                        module: m.id.clone(),
                        kind: StaticDependencyNodeKind::Unit,
                        member_kind: None,
                        severity: None,
                    });
                }
                IrDeclBody::Const { name, .. } => {
                    b.const_decls_global.insert(name.clone(), decl);
                    b.add_node(StaticDependencyNode {
                        id: format!("const:{name}"),
                        module: m.id.clone(),
                        kind: StaticDependencyNodeKind::Const,
                        member_kind: None,
                        severity: None,
                    });
                }
                IrDeclBody::Func { name, .. } => {
                    b.func_decls_global.insert(name.clone(), decl);
                    b.add_node(StaticDependencyNode {
                        id: format!("func:{name}"),
                        module: m.id.clone(),
                        kind: StaticDependencyNodeKind::Func,
                        member_kind: None,
                        severity: None,
                    });
                }
                IrDeclBody::Input { name, .. } => {
                    if strip_root.and_then(|sr| sr.input_name.as_deref()) != Some(name.as_str()) {
                        let id = format!("input:{name}");
                        b.add_node(StaticDependencyNode {
                            id: id.clone(),
                            module: m.id.clone(),
                            kind: StaticDependencyNodeKind::Input,
                            member_kind: None,
                            severity: None,
                        });
                        b.single_roots.push(id);
                    }
                }
                IrDeclBody::Output { name, .. } => {
                    let id = format!("output:{name}");
                    b.add_node(StaticDependencyNode {
                        id: id.clone(),
                        module: m.id.clone(),
                        kind: StaticDependencyNodeKind::Output,
                        member_kind: None,
                        severity: None,
                    });
                    b.single_roots.push(id);
                }
                IrDeclBody::Type { name, .. } => {
                    b.type_decls_global
                        .insert(name.clone(), (m.id.as_str(), decl));
                    let tid = b.type_node_id(name);
                    b.add_node(StaticDependencyNode {
                        id: tid,
                        module: m.id.clone(),
                        kind: StaticDependencyNodeKind::Type,
                        member_kind: None,
                        severity: None,
                    });
                }
                IrDeclBody::Import { .. } | IrDeclBody::ReExport { .. } => {}
            }
        }
    }

    fn register_parent_shape(
        sh: &StaticShape,
        owner_name: &str,
        parent_recs: &mut HashMap<String, BTreeSet<String>>,
    ) {
        match sh {
            StaticShape::Rec(rname) => {
                parent_recs
                    .entry(rname.clone())
                    .or_default()
                    .insert(owner_name.to_string());
            }
            StaticShape::Arr(e) => register_parent_shape(e, owner_name, parent_recs),
            StaticShape::Map(v) => register_parent_shape(v, owner_name, parent_recs),
            StaticShape::Union(arms) => {
                for a in arms {
                    register_parent_shape(a, owner_name, parent_recs);
                }
            }
            _ => {}
        }
    }

    let type_names: Vec<String> = b.type_decls_global.keys().cloned().collect();
    for name in type_names {
        let (_, decl) = b.type_decls_global[&name];
        let IrDeclBody::Type { ty, .. } = &decl.body else {
            continue;
        };
        let mut members_map = HashMap::new();
        let mut visited = HashSet::new();
        b.collect_record_members_of_type(ty, &mut visited, &mut members_map);
        let is_rec = !members_map.is_empty()
            || matches!(ty, IrType::Record { .. })
            || matches!(ty, IrType::Named { ext: Some(ex), .. } if matches!(&**ex, IrType::Record { .. }));
        if is_rec {
            for mem in members_map.values() {
                let mty = match &mem.body {
                    IrMemberBody::Required { ty, .. }
                    | IrMemberBody::Optional { ty, .. }
                    | IrMemberBody::Defaulted { ty, .. } => Some(ty),
                    IrMemberBody::Derived { ty, .. } | IrMemberBody::Hidden { ty, .. } => {
                        ty.as_ref()
                    }
                    _ => None,
                };
                if let Some(t) = mty {
                    let s = b.shape_of_type(t, &HashSet::new());
                    register_parent_shape(&s, &name, &mut b.parent_recs);
                }
            }
            b.rec_member_decls.insert(name, members_map);
        }
    }

    for m in &envelope.modules {
        for decl in &m.declarations {
            match &decl.body {
                IrDeclBody::Type {
                    name,
                    params,
                    ty,
                    tail,
                } => {
                    let mut t_params = HashSet::new();
                    for p in params {
                        t_params.insert(p.name.clone());
                    }
                    let t_id = b.type_node_id(name);
                    let base_sc = ScopeNames {
                        mod_id: &m.id,
                        type_params: t_params.clone(),
                        record_type: Some(name.clone()),
                        locals: HashMap::new(),
                    };
                    match ty {
                        IrType::Record { members, .. } => {
                            b.walk_record_decl_members(members, name, &base_sc, &[]);
                        }
                        IrType::Named {
                            name: base_name,
                            ext: Some(ex),
                            ..
                        } if matches!(&**ex, IrType::Record { .. }) => {
                            if b.type_decls_global.contains_key(base_name) {
                                let base_id = b.type_node_id(base_name);
                                b.add_edge(&t_id, &base_id, DependencyEdgeKind::Type);
                            }
                            if let IrType::Record { members, .. } = &**ex {
                                b.walk_record_decl_members(members, name, &base_sc, &[]);
                            }
                        }
                        _ => {
                            let no_rec_sc = ScopeNames {
                                mod_id: &m.id,
                                type_params: t_params,
                                record_type: None,
                                locals: HashMap::new(),
                            };
                            b.walk_type_edges(ty, &t_id, &no_rec_sc, DependencyEdgeKind::Type);
                        }
                    }
                    b.walk_else_tail(tail.as_ref(), &t_id, &base_sc);
                }
                IrDeclBody::Diagnostic {
                    name,
                    params,
                    template,
                    ..
                } => {
                    let d_id = format!("diagnostic:{name}");
                    let mut locals = HashMap::new();
                    let empty_sc = ScopeNames {
                        mod_id: &m.id,
                        type_params: HashSet::new(),
                        record_type: None,
                        locals: HashMap::new(),
                    };
                    for p in params {
                        b.walk_type_edges(&p.ty, &d_id, &empty_sc, DependencyEdgeKind::Type);
                        locals.insert(p.name.clone(), b.shape_of_type(&p.ty, &HashSet::new()));
                    }
                    let sc = ScopeNames {
                        mod_id: &m.id,
                        type_params: HashSet::new(),
                        record_type: None,
                        locals,
                    };
                    for p in template {
                        if let IrTemplatePart::Expr(ex) = p {
                            b.walk_expr(ex, &d_id, &sc, DependencyEdgeKind::Member);
                        }
                    }
                }
                IrDeclBody::Const { name, ty, expr } => {
                    let c_id = format!("const:{name}");
                    let sc = ScopeNames {
                        mod_id: &m.id,
                        type_params: HashSet::new(),
                        record_type: None,
                        locals: HashMap::new(),
                    };
                    if let Some(t) = ty {
                        b.walk_type_edges(t, &c_id, &sc, DependencyEdgeKind::Type);
                    }
                    b.walk_expr(expr, &c_id, &sc, DependencyEdgeKind::Member);
                }
                IrDeclBody::Func {
                    name,
                    params,
                    ret,
                    body,
                } => {
                    let f_id = format!("func:{name}");
                    let mut locals = HashMap::new();
                    let empty_sc = ScopeNames {
                        mod_id: &m.id,
                        type_params: HashSet::new(),
                        record_type: None,
                        locals: HashMap::new(),
                    };
                    for p in params {
                        b.walk_type_edges(&p.ty, &f_id, &empty_sc, DependencyEdgeKind::Type);
                        locals.insert(p.name.clone(), b.shape_of_type(&p.ty, &HashSet::new()));
                    }
                    if let Some(r) = ret {
                        b.walk_type_edges(r, &f_id, &empty_sc, DependencyEdgeKind::Type);
                    }
                    let sc = ScopeNames {
                        mod_id: &m.id,
                        type_params: HashSet::new(),
                        record_type: None,
                        locals,
                    };
                    b.walk_expr(body, &f_id, &sc, DependencyEdgeKind::Member);
                }
                IrDeclBody::Input {
                    name, ty, fallback, ..
                } => {
                    if strip_root.and_then(|sr| sr.input_name.as_deref()) == Some(name.as_str()) {
                        continue;
                    }
                    let i_id = format!("input:{name}");
                    let sc = ScopeNames {
                        mod_id: &m.id,
                        type_params: HashSet::new(),
                        record_type: None,
                        locals: HashMap::new(),
                    };
                    b.walk_type_edges(ty, &i_id, &sc, DependencyEdgeKind::Type);
                    if let Some(fb) = fallback {
                        b.walk_expr(fb, &i_id, &sc, DependencyEdgeKind::Member);
                    }
                }
                IrDeclBody::Output { name, ty, expr } => {
                    let o_id = format!("output:{name}");
                    let sc = ScopeNames {
                        mod_id: &m.id,
                        type_params: HashSet::new(),
                        record_type: None,
                        locals: HashMap::new(),
                    };
                    b.walk_type_edges(ty, &o_id, &sc, DependencyEdgeKind::Type);
                    b.walk_expr(expr, &o_id, &sc, DependencyEdgeKind::Member);
                }
                IrDeclBody::Dimension { name, terms } => {
                    let dim_id = format!("dimension:{name}");
                    if let Some(ts) = terms {
                        for term in ts {
                            let target = b.ensure_dimension_node(&term.name, &m.id);
                            b.add_edge(&dim_id, &target, DependencyEdgeKind::Bound);
                        }
                    }
                }
                IrDeclBody::Unit {
                    name,
                    dim,
                    factor,
                    base,
                } => {
                    let u_id = format!("unit:{name}");
                    if let Some(dname) = dim {
                        let target = b.ensure_dimension_node(dname, &m.id);
                        b.add_edge(&u_id, &target, DependencyEdgeKind::Bound);
                    }
                    if let Some(bname) = base {
                        let target = b.ensure_unit_node(bname, &m.id);
                        b.add_edge(&u_id, &target, DependencyEdgeKind::Bound);
                    }
                    if let Some(fac) = factor {
                        let sc = ScopeNames {
                            mod_id: &m.id,
                            type_params: HashSet::new(),
                            record_type: None,
                            locals: HashMap::new(),
                        };
                        b.walk_expr(fac, &u_id, &sc, DependencyEdgeKind::Member);
                    }
                }
                IrDeclBody::Import { .. } | IrDeclBody::ReExport { .. } => {}
            }
        }
    }

    let nodes: Vec<StaticDependencyNode> = b.nodes_map.into_values().collect();
    let mut edges: Vec<StaticDependencyEdge> = b
        .edge_map
        .into_iter()
        .map(|(from, to, via)| StaticDependencyEdge { from, to, via })
        .collect();
    edges.sort_by(|x, y| {
        x.from
            .cmp(&y.from)
            .then_with(|| x.to.cmp(&y.to))
            .then_with(|| x.via.as_str().cmp(y.via.as_str()))
    });

    let mut all_ids = BTreeSet::new();
    for n in &nodes {
        all_ids.insert(n.id.clone());
    }
    for e in &edges {
        all_ids.insert(e.from.clone());
        all_ids.insert(e.to.clone());
    }
    let sorted_ids: Vec<String> = all_ids.into_iter().collect();
    let mut forward_sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut reverse_sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for id in &sorted_ids {
        forward_sets.insert(id.clone(), BTreeSet::new());
        reverse_sets.insert(id.clone(), BTreeSet::new());
    }
    for e in &edges {
        forward_sets.get_mut(&e.from).unwrap().insert(e.to.clone());
        reverse_sets.get_mut(&e.to).unwrap().insert(e.from.clone());
    }
    let forward: BTreeMap<String, Vec<String>> = forward_sets
        .into_iter()
        .map(|(k, s)| (k, s.into_iter().collect()))
        .collect();
    let reverse: BTreeMap<String, Vec<String>> = reverse_sets
        .into_iter()
        .map(|(k, s)| (k, s.into_iter().collect()))
        .collect();
    let forward_transitive = compute_transitive_map(&sorted_ids, &forward);
    let reverse_transitive = compute_transitive_map(&sorted_ids, &reverse);

    StaticDependencyGraph {
        nodes,
        edges,
        forward,
        reverse,
        forward_transitive,
        reverse_transitive,
    }
}

fn normalize_engine_node_key(raw_key: &str, strip_root: Option<&str>) -> Option<String> {
    if raw_key.starts_with("round:") {
        return None;
    }
    if let Some(rest) = raw_key.strip_prefix("snapshot:") {
        return normalize_engine_node_key(rest, strip_root);
    }
    if let Some(body) = raw_key.strip_prefix("const:") {
        let name = body.split_once('|').map(|(_, r)| r).unwrap_or(body);
        return Some(format!("const:{name}"));
    }
    if let Some(body) = raw_key.strip_prefix("edge:") {
        let mut parts = body.splitn(3, '|');
        if let (Some(ty), Some(member), Some(target)) = (parts.next(), parts.next(), parts.next()) {
            let norm_target = normalize_trace_path(target, strip_root);
            return Some(format!("edge:{ty}|{member}|{norm_target}"));
        }
        return Some(raw_key.to_string());
    }
    if let Some(body) = raw_key.strip_prefix("assert:") {
        if let Some((inst, rest)) = body.split_once('#') {
            return Some(format!(
                "assert:{}#{rest}",
                normalize_trace_path(inst, strip_root)
            ));
        }
        return Some(format!("assert:{}", normalize_trace_path(body, strip_root)));
    }
    if let Some(rname) = raw_key.strip_prefix("root:") {
        let mapped = if strip_root == Some(rname) {
            "$"
        } else {
            rname
        };
        return Some(format!("root:{mapped}"));
    }
    if let Some(vpath) = raw_key.strip_prefix("value:") {
        return Some(format!("value:{}", normalize_trace_path(vpath, strip_root)));
    }
    Some(normalize_trace_path(raw_key, strip_root))
}

fn build_runtime_dependency_trace(
    entry: &Rc<Module>,
    eng: Option<&Rc<Engine>>,
    diagnostics: &[CoreDiagnostic],
    strip_root: Option<&str>,
) -> RuntimeDependencyTrace {
    let issues: Vec<SchemaIssue> = diagnostics
        .iter()
        .map(|d| core_diag_to_schema_issue(d, strip_root))
        .collect();
    let ok = !diagnostics.iter().any(|d| d.severity == IrSeverity::Error);
    let insts = entry.env.registry_snapshot();
    let mut inst_by_norm_path: HashMap<String, crate::engine::Inst> = HashMap::new();
    for inst in &insts {
        let p = normalize_trace_path(&path_str(&inst.borrow().path, None), strip_root);
        inst_by_norm_path.insert(p, inst.clone());
    }

    let mut instances = Vec::with_capacity(insts.len());
    let mut instances_by_type_sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for inst in &insts {
        let b = inst.borrow();
        let p = normalize_trace_path(&path_str(&b.path, None), strip_root);
        let parent = b
            .parent
            .as_ref()
            .map(|par| normalize_trace_path(&path_str(&par.borrow().path, None), strip_root));
        if let Some(tname) = &b.type_name {
            instances_by_type_sets
                .entry(tname.clone())
                .or_default()
                .insert(p.clone());
        }
        instances.push(RuntimeInstanceNode {
            path: p,
            type_name: b.type_name.clone(),
            parent,
        });
    }
    instances.sort_by(|a, b| a.path.cmp(&b.path));
    let instances_by_type: BTreeMap<String, Vec<String>> = instances_by_type_sets
        .into_iter()
        .map(|(k, s)| (k, s.into_iter().collect()))
        .collect();

    let mut refs = Vec::new();
    let mut ref_seen: HashSet<(String, String, String, String)> = HashSet::new();
    fn collect_ref_value(
        from_path: &str,
        member: &str,
        slot_path: &str,
        v: &Value,
        strip_root: Option<&str>,
        inst_by_norm_path: &HashMap<String, crate::engine::Inst>,
        ref_seen: &mut HashSet<(String, String, String, String)>,
        refs: &mut Vec<RuntimeRefEdge>,
    ) {
        match v {
            Value::Ref(segs) => {
                let to_path = normalize_trace_path(&path_str(segs, None), strip_root);
                let target_type = inst_by_norm_path
                    .get(&to_path)
                    .and_then(|inst| inst.borrow().type_name.clone());
                let key = (
                    from_path.to_string(),
                    member.to_string(),
                    slot_path.to_string(),
                    to_path.clone(),
                );
                if ref_seen.insert(key) {
                    refs.push(RuntimeRefEdge {
                        from: from_path.to_string(),
                        member: member.to_string(),
                        slot_path: slot_path.to_string(),
                        to: to_path,
                        target_type,
                    });
                }
            }
            Value::Arr(a) => {
                for (idx, it) in a.borrow().items.iter().enumerate() {
                    collect_ref_value(
                        from_path,
                        member,
                        &format!("{slot_path}[{idx}]"),
                        it,
                        strip_root,
                        inst_by_norm_path,
                        ref_seen,
                        refs,
                    );
                }
            }
            Value::Map(m) => {
                for (k, mv) in &m.borrow().entries {
                    collect_ref_value(
                        from_path,
                        member,
                        &format!("{slot_path}[{}]", json_str(k)),
                        mv,
                        strip_root,
                        inst_by_norm_path,
                        ref_seen,
                        refs,
                    );
                }
            }
            _ => {}
        }
    }
    for inst in &insts {
        let b = inst.borrow();
        let from_path = normalize_trace_path(&path_str(&b.path, None), strip_root);
        for (member, slot) in &b.slots {
            if slot.state == SlotState::Ok {
                collect_ref_value(
                    &from_path,
                    member.as_ref(),
                    &format!("{from_path}.{member}"),
                    &slot.value,
                    strip_root,
                    &inst_by_norm_path,
                    &mut ref_seen,
                    &mut refs,
                );
            }
        }
    }
    refs.sort_by(|a, b| {
        a.from
            .cmp(&b.from)
            .then_with(|| a.slot_path.cmp(&b.slot_path))
            .then_with(|| a.to.cmp(&b.to))
    });
    let mut outbound_refs: BTreeMap<String, Vec<RuntimeRefEdge>> = BTreeMap::new();
    let mut inbound_refs: BTreeMap<String, Vec<RuntimeRefEdge>> = BTreeMap::new();
    for r in &refs {
        outbound_refs
            .entry(r.from.clone())
            .or_default()
            .push(r.clone());
        inbound_refs
            .entry(r.to.clone())
            .or_default()
            .push(r.clone());
    }

    let raw_trace: Vec<ConstraintTraceEntry> = eng
        .map(|e| e.constraint_trace.borrow().clone())
        .unwrap_or_default();
    let mut constraints: Vec<RuntimeConstraintStatus> = raw_trace
        .into_iter()
        .map(|c| {
            let norm_reads: BTreeSet<String> = c
                .reads
                .iter()
                .filter_map(|r| normalize_engine_node_key(r, strip_root))
                .collect();
            let id = normalize_engine_node_key(&c.id, strip_root).unwrap_or(c.id);
            RuntimeConstraintStatus {
                id,
                instance: normalize_trace_path(&c.instance, strip_root),
                type_name: c.type_name,
                name: c.name,
                severity: IrSeverity::parse_str(&c.severity).unwrap_or(IrSeverity::Error),
                status: c.status,
                reads: norm_reads.into_iter().collect(),
            }
        })
        .collect();
    constraints.sort_by(|a, b| a.id.cmp(&b.id));

    let mut forward_sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for c in &constraints {
        let fset = forward_sets.entry(c.id.clone()).or_default();
        for r in &c.reads {
            fset.insert(r.clone());
        }
        for r in &c.reads {
            forward_sets.entry(r.clone()).or_default();
        }
    }
    if let Some(e) = eng {
        for (reader_raw, deps_raw) in e.query_dependencies() {
            let Some(reader) = normalize_engine_node_key(&reader_raw, strip_root) else {
                continue;
            };
            forward_sets.entry(reader.clone()).or_default();
            for dep_raw in deps_raw {
                let Some(dep) = normalize_engine_node_key(&dep_raw, strip_root) else {
                    continue;
                };
                if dep == reader {
                    continue;
                }
                forward_sets.get_mut(&reader).unwrap().insert(dep.clone());
                forward_sets.entry(dep.clone()).or_default();
                if let Some(rest) = dep.strip_prefix("edge:") {
                    let mut parts = rest.splitn(3, '|');
                    if let (Some(edge_type), Some(edge_member)) = (parts.next(), parts.next()) {
                        for cand in &insts {
                            let cb = cand.borrow();
                            if cb.type_name.as_deref() != Some(edge_type)
                                || !cb.has_slot(edge_member)
                            {
                                continue;
                            }
                            let slot_key = format!(
                                "{}.{edge_member}",
                                normalize_trace_path(&path_str(&cb.path, None), strip_root)
                            );
                            forward_sets.get_mut(&dep).unwrap().insert(slot_key.clone());
                            forward_sets.entry(slot_key).or_default();
                        }
                    }
                }
            }
        }
    }
    for inst_node in &instances {
        if let Some(raw_inst) = inst_by_norm_path.get(&inst_node.path) {
            for (member, slot) in &raw_inst.borrow().slots {
                if slot.kind != MKind::Opt || slot.state != SlotState::Absent {
                    forward_sets
                        .entry(format!("{}.{member}", inst_node.path))
                        .or_default();
                }
            }
        }
    }

    let all_keys: Vec<String> = forward_sets.keys().cloned().collect();
    let mut reverse_sets: BTreeMap<String, BTreeSet<String>> = all_keys
        .iter()
        .map(|k| (k.clone(), BTreeSet::new()))
        .collect();
    for (reader, deps) in &forward_sets {
        for dep in deps {
            if let Some(rset) = reverse_sets.get_mut(dep) {
                rset.insert(reader.clone());
            }
        }
    }
    let forward: BTreeMap<String, Vec<String>> = forward_sets
        .into_iter()
        .map(|(k, s)| (k, s.into_iter().collect()))
        .collect();
    let reverse: BTreeMap<String, Vec<String>> = reverse_sets
        .into_iter()
        .map(|(k, s)| (k, s.into_iter().collect()))
        .collect();
    let forward_transitive = compute_transitive_map(&all_keys, &forward);
    let reverse_transitive = compute_transitive_map(&all_keys, &reverse);

    RuntimeDependencyTrace {
        ok,
        value: None,
        outputs_json: None,
        outputs_value: None,
        issues,
        instances,
        instances_by_type,
        refs,
        outbound_refs,
        inbound_refs,
        constraints,
        forward,
        reverse,
        forward_transitive,
        reverse_transitive,
    }
}

struct CompiledUnitMeta {
    id: String,
    default_source: String,
    decl_sources: Vec<(Loc, String)>,
    unit: ModuleUnit,
}

/// Compiled, static-checked Decl universe ready for validation, evaluation, and inspection.
#[derive(Clone)]
pub struct CompiledModel {
    entry_file: String,
    compile_diags: Vec<CoreDiagnostic>,
    summary: ModelSummary,
    portable: bool,
    envelope: IrEnvelope,
    linked_modules: Vec<Rc<Module>>,
    linked_entry: Rc<Module>,
    programs_cache: Rc<Programs>,
    static_deps_cache: RefCell<HashMap<String, StaticDependencyGraph>>,
}

impl std::fmt::Debug for CompiledModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledModel")
            .field("entry_file", &self.entry_file)
            .field("portable", &self.portable)
            .finish()
    }
}

impl std::fmt::Debug for CompiledUnitMeta {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledUnitMeta")
            .field("id", &self.id)
            .finish()
    }
}

fn engine_value_to_core_value(
    eng: &Engine,
    val: &crate::semantics::Value,
    root_name: &str,
) -> Result<CoreValue, String> {
    use crate::semantics::Value;
    match val {
        Value::Null => Ok(CoreValue::Null),
        Value::Bool(b) => Ok(CoreValue::Bool(*b)),
        Value::Int(Num::Small(n)) => Ok(CoreValue::Int(num_bigint::BigInt::from(*n))),
        Value::Int(Num::Big(b)) => Ok(CoreValue::Int((**b).clone())),
        Value::Float(f) => {
            if !f.is_finite() {
                Ok(CoreValue::Null)
            } else {
                Ok(CoreValue::Float(if *f == 0.0 { 0.0 } else { *f }))
            }
        }
        Value::Str(s) => Ok(CoreValue::Str(s.to_string())),
        Value::Ref(segs) => Ok(CoreValue::Str(path_str(segs, Some(root_name)))),
        Value::Arr(arr) => {
            let arr = arr.borrow();
            let mut out = Vec::with_capacity(arr.items.len());
            for item in &arr.items {
                out.push(engine_value_to_core_value(eng, item, root_name)?);
            }
            Ok(CoreValue::Array(out))
        }
        Value::Map(map) => {
            let map = map.borrow();
            let mut out = Vec::with_capacity(map.entries.len());
            for (k, mv) in &map.entries {
                out.push((k.clone(), engine_value_to_core_value(eng, mv, root_name)?));
            }
            Ok(CoreValue::Object(out))
        }
        Value::Rec(rec) => {
            let rec_ref = rec.borrow();
            if rec_ref.slots.iter().any(|(_, s)| {
                !s.hidden
                    && !matches!(
                        s.state,
                        SlotState::Ok | SlotState::Absent | SlotState::Invalid
                    )
            }) {
                drop(rec_ref);
                return json_to_core_value(&eng.serialize(val, root_name, false));
            }
            let mut out = Vec::with_capacity(rec_ref.slots.len() + rec_ref.extras.len());
            let mut seen: Vec<&str> =
                Vec::with_capacity(rec_ref.slots.len() + rec_ref.extras.len());
            for k in &*rec_ref.entry_order {
                if let Some(s) = rec_ref.slot(k) {
                    if !s.hidden
                        && s.kind != MKind::Der
                        && matches!(s.state, SlotState::Ok)
                        && !matches!(s.value, Value::Absent)
                    {
                        seen.push(k.as_str());
                        out.push((
                            k.clone(),
                            engine_value_to_core_value(eng, &s.value, root_name)?,
                        ));
                    }
                } else if let Some(ev) = rec_ref.extra(k) {
                    seen.push(k.as_str());
                    out.push((k.clone(), engine_value_to_core_value(eng, ev, root_name)?));
                }
            }
            for (k, s) in &rec_ref.slots {
                if s.hidden
                    || s.kind == MKind::Der
                    || !matches!(s.state, SlotState::Ok)
                    || matches!(s.value, Value::Absent)
                    || seen.contains(&k.as_ref())
                {
                    continue;
                }
                seen.push(k.as_ref());
                out.push((
                    k.to_string(),
                    engine_value_to_core_value(eng, &s.value, root_name)?,
                ));
            }
            for (k, ev) in &rec_ref.extras {
                if !seen.contains(&k.as_str()) {
                    seen.push(k.as_str());
                    out.push((k.clone(), engine_value_to_core_value(eng, ev, root_name)?));
                }
            }
            for (k, s) in &rec_ref.slots {
                if s.hidden
                    || !matches!(s.state, SlotState::Ok)
                    || matches!(s.value, Value::Absent)
                    || seen.contains(&k.as_ref())
                {
                    continue;
                }
                out.push((
                    k.to_string(),
                    engine_value_to_core_value(eng, &s.value, root_name)?,
                ));
            }
            Ok(CoreValue::Object(out))
        }
        _ => json_to_core_value(&eng.serialize(val, root_name, false)),
    }
}

struct ResetUniverseGuard<'a>(&'a CompiledModel);
impl Drop for ResetUniverseGuard<'_> {
    fn drop(&mut self) {
        self.0.reset_linked_universe();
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

    /// Borrow the underlying validated IR envelope.
    pub fn envelope(&self) -> &IrEnvelope {
        &self.envelope
    }

    /// Borrow the shared query-engine [`Programs`] cache reused across evaluations.
    pub fn programs_cache(&self) -> &Rc<Programs> {
        &self.programs_cache
    }

    pub(crate) fn linked_entry(&self) -> &Rc<Module> {
        &self.linked_entry
    }

    /// Return the compile-time bidirectional dependency graph across types, members, constraints, diagnostics, bounds, and refs.
    pub fn dependencies(&self, strip_root: Option<&StripRootSpec>) -> StaticDependencyGraph {
        let key = strip_root
            .map(|sr| {
                format!(
                    "{}\0{}",
                    sr.type_name.as_deref().unwrap_or(""),
                    sr.input_name.as_deref().unwrap_or("")
                )
            })
            .unwrap_or_default();
        if let Some(hit) = self.static_deps_cache.borrow().get(&key) {
            return hit.clone();
        }
        let graph = build_static_dependency_graph(&self.envelope, &self.linked_modules, strip_root);
        self.static_deps_cache
            .borrow_mut()
            .insert(key, graph.clone());
        graph
    }

    /// Return sorted upstream dependencies read or referenced by `id`.
    pub fn deps_of(&self, id: &str, options: &DependencyQueryOptions) -> Vec<String> {
        let graph = self.dependencies(options.strip_root.as_ref());
        let map = if options.transitive {
            &graph.forward_transitive
        } else {
            &graph.forward
        };
        map.get(id).cloned().unwrap_or_default()
    }

    /// Return sorted downstream dependents impacted by `id`.
    pub fn dependents_of(&self, id: &str, options: &DependencyQueryOptions) -> Vec<String> {
        let graph = self.dependencies(options.strip_root.as_ref());
        let map = if options.transitive {
            &graph.reverse_transitive
        } else {
            &graph.reverse
        };
        map.get(id).cloned().unwrap_or_default()
    }

    pub(crate) fn resolve_input_rt(&self, name: &str) -> Option<crate::semantics::RT> {
        let ast = self.linked_entry.env.inputs.borrow().get(name)?.0.clone();
        self.linked_entry.env.resolve(&ast, None).ok()
    }

    pub(crate) fn linked_entry_env(&self) -> &Rc<crate::semantics::Env> {
        &self.linked_entry.env
    }

    /// Return the pointer address of the cached query program table (diagnostic/cache-reuse check).
    #[doc(hidden)]
    pub fn programs_ptr_addr(&self) -> usize {
        Rc::as_ptr(&self.programs_cache) as usize
    }

    fn reset_linked_universe(&self) {
        self.linked_entry.env.roots_clear();
        self.linked_entry.env.registry_clear();
        self.linked_entry.env.diag_set(Vec::new());
        for mod_rc in &self.linked_modules {
            mod_rc.env.muted.set(0);
            *mod_rc.env.const_diag_sink.borrow_mut() = None;
            *mod_rc.env.const_eval.borrow_mut() = None;
            *mod_rc.env.expr_eval.borrow_mut() = None;
            *mod_rc.env.tagger.borrow_mut() = None;
            for c in mod_rc.env.consts.borrow().values() {
                c.state.set(false);
                *c.value.borrow_mut() = Value::Undef;
            }
        }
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
                    .map_err(|_| {
                        make_core_diagnostic(
                            &self.entry_file,
                            IrSeverity::Error,
                            "bound document is not well-formed JSON",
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
        track: bool,
        trace_per_constraint: bool,
    ) -> (Option<Rc<Module>>, Option<Rc<Engine>>, Vec<CoreDiagnostic>) {
        self.reset_linked_universe();
        let binds = match self.bind_inputs(&self.linked_modules, inputs) {
            Ok(b) => b,
            Err(diag) => {
                let mut all = self.compile_diags.clone();
                all.push(diag);
                return (Some(self.linked_entry.clone()), None, all);
            }
        };
        let (eng, diags) = run_universe_with_options(
            &self.linked_modules,
            &self.linked_entry,
            binds,
            RunUniverseOptions {
                programs: Some(self.programs_cache.clone()),
                track,
                trace_per_constraint,
            },
        );
        let mut all = self.compile_diags.clone();
        for d in &diags {
            all.push(diag_to_core_diagnostic(&self.entry_file, d));
        }
        (Some(self.linked_entry.clone()), Some(eng), all)
    }

    /// Validate bound inputs (or fallbacks) and return compile warnings + runtime diagnostics.
    pub fn validate(&self, inputs: &IndexMap<String, CoreInput>) -> ValidateResult {
        let (_, _eng_opt, diagnostics) = self.run_with_inputs(inputs, false, false);
        let _reset = ResetUniverseGuard(self);
        let has_err = diagnostics.iter().any(|d| d.severity == IrSeverity::Error);
        ValidateResult {
            ok: !has_err,
            diagnostics,
            portable: self.portable,
        }
    }

    /// Evaluate requested or exported entry outputs, returning canonical JSON and lossless [`CoreValue`]s.
    pub fn evaluate(&self, options: &EvaluateOptions) -> EvaluateResult {
        self.evaluate_with_mode(options, true)
    }

    /// Evaluate requested or exported entry outputs directly to [`CoreValue`]s without JSON serialization.
    pub fn evaluate_value_only(&self, options: &EvaluateOptions) -> EvaluateResult {
        self.evaluate_with_mode(options, false)
    }

    fn evaluate_with_mode(&self, options: &EvaluateOptions, include_json: bool) -> EvaluateResult {
        let (entry_opt, eng_opt, diagnostics) = self.run_with_inputs(&options.inputs, false, false);
        let _reset = ResetUniverseGuard(self);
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
            if include_json {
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
            } else {
                match engine_value_to_core_value(&eng, &val, &name) {
                    Ok(cv) => {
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
        }
        EvaluateResult {
            ok: true,
            outputs_json,
            outputs_value,
            diagnostics,
            portable: self.portable,
        }
    }

    /// Execute an opt-in tracked run returning instances, `ref<T>` links, per-constraint traces, and forward/reverse read maps.
    pub fn trace_dependencies(
        &self,
        inputs: &IndexMap<String, CoreInput>,
        options: &TraceOptions,
    ) -> RuntimeDependencyTrace {
        let (entry_opt, eng_opt, diagnostics) = self.run_with_inputs(inputs, true, true);
        let _reset = ResetUniverseGuard(self);
        let entry = entry_opt.as_ref().unwrap_or(&self.linked_entry);
        let mut trace = build_runtime_dependency_trace(
            entry,
            eng_opt.as_ref(),
            &diagnostics,
            options.strip_root.as_deref(),
        );
        if trace.ok {
            if let Some(eng) = eng_opt {
                let names: Vec<String> = match &options.outputs {
                    Some(explicit) => explicit.clone(),
                    None => entry
                        .decls
                        .iter()
                        .filter_map(|d| match (&d.body, d.exported) {
                            (crate::ast::DeclBody::Output { name, .. }, true) => Some(name.clone()),
                            _ => None,
                        })
                        .collect(),
                };
                if !names.is_empty() {
                    let mut outputs_json = IndexMap::new();
                    let mut outputs_value = IndexMap::new();
                    for name in names {
                        if let Some(val) = entry.env.root(&name) {
                            let json_text = eng.serialize(&val, &name, false);
                            if let Ok(cv) = json_to_core_value(&json_text) {
                                outputs_json.insert(name.clone(), json_text);
                                outputs_value.insert(name, cv);
                            }
                        }
                    }
                    trace.outputs_json = Some(outputs_json);
                    trace.outputs_value = Some(outputs_value);
                }
            }
        }
        trace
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
        *mod_linked.env.const_diag_sink.borrow_mut() = None;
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
        entry_file,
        compile_diags: diagnostics.clone(),
        summary,
        portable,
        envelope: envelope.clone(),
        linked_modules: linked.modules,
        linked_entry: linked.entry.expect("checked linked entry"),
        programs_cache: Rc::new(Programs::default()),
        static_deps_cache: RefCell::new(HashMap::new()),
    };
    CompileResult {
        ok: true,
        model: Some(model),
        diagnostics,
        portable,
    }
}
