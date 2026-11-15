//! The Stage 2 schema corpus (`tests/schema/cases.json`) driven through `decl_lang::core`
//! (`Type`, `TypeCompiler`, `SchemaExpr`, `to_json_schema`, `from_json_schema`,
//! `dependencies`, `trace_dependencies_json`): every case executes from the repository
//! root and serializes to a JSON array matching `tests/schema/expected.json` byte-for-byte.
//!
//!     cargo run --release --example schema_corpus
use decl_lang::core::*;
use decl_lang::semantics::{js_num_str, json_str, read_json, Value};
use indexmap::IndexMap;
use num_bigint::BigInt;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The repository root: the crate's parent.
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()
        .unwrap()
}

// ---------------- Local JVal serializer matching JS JSON.stringify(..., null, 2) ----------------

#[derive(Clone, PartialEq)]
enum JVal {
    Null,
    Bool(bool),
    IntNum(String),
    Float(f64),
    Str(String),
    Arr(Vec<JVal>),
    Obj(Vec<(String, JVal)>),
}

impl JVal {
    fn from_core(cv: &CoreValue) -> Self {
        match cv {
            CoreValue::Null => JVal::Null,
            CoreValue::Bool(b) => JVal::Bool(*b),
            CoreValue::Int(i) => JVal::IntNum(i.to_string()),
            CoreValue::Float(f) => JVal::Float(*f),
            CoreValue::Str(s) => JVal::Str(s.clone()),
            CoreValue::Array(items) => JVal::Arr(items.iter().map(JVal::from_core).collect()),
            CoreValue::Object(entries) => JVal::Obj(
                entries
                    .iter()
                    .map(|(k, v)| (k.clone(), JVal::from_core(v)))
                    .collect(),
            ),
        }
    }

    fn issue(iss: &SchemaIssue) -> Self {
        let mut fields = Vec::new();
        if let Some(code) = &iss.code {
            fields.push(("code".into(), JVal::Str(code.clone())));
        }
        if let Some(id) = &iss.id {
            fields.push(("id".into(), JVal::Str(id.clone())));
        }
        fields.push(("severity".into(), JVal::Str(iss.severity.as_str().into())));
        fields.push(("message".into(), JVal::Str(iss.message.clone())));
        fields.push((
            "path".into(),
            JVal::Arr(
                iss.path
                    .iter()
                    .map(|seg| match seg {
                        PathSeg::Key(k) => JVal::Str(k.clone()),
                        PathSeg::Index(i) => JVal::IntNum(i.to_string()),
                    })
                    .collect(),
            ),
        ));
        fields.push(("decl_path".into(), JVal::Str(iss.decl_path.clone())));
        JVal::Obj(fields)
    }

    fn outcome(res: &ValidationOutcome<CoreValue>) -> Self {
        let mut fields = vec![("ok".into(), JVal::Bool(res.ok))];
        if let Some(v) = &res.value {
            fields.push(("value".into(), JVal::from_core(v)));
        }
        fields.push((
            "issues".into(),
            JVal::Arr(res.issues.iter().map(JVal::issue).collect()),
        ));
        fields.push((
            "warnings".into(),
            JVal::Arr(res.warnings.iter().map(JVal::issue).collect()),
        ));
        JVal::Obj(fields)
    }

    fn loss(l: &SchemaLoss) -> Self {
        JVal::Obj(vec![
            ("kind".into(), JVal::Str(l.kind.as_str().into())),
            ("path".into(), JVal::Str(l.path.clone())),
            ("construct".into(), JVal::Str(l.construct.clone())),
            ("boundary".into(), JVal::Str(l.boundary.as_str().into())),
            ("impact".into(), JVal::Str(l.impact.as_str().into())),
            ("detail".into(), JVal::Str(l.detail.clone())),
        ])
    }

    fn constraint_status(c: &RuntimeConstraintStatus) -> Self {
        let mut fields = vec![
            ("id".into(), JVal::Str(c.id.clone())),
            ("instance".into(), JVal::Str(c.instance.clone())),
        ];
        if let Some(t) = &c.type_name {
            fields.push(("type".into(), JVal::Str(t.clone())));
        }
        fields.push(("name".into(), JVal::Str(c.name.clone())));
        fields.push(("severity".into(), JVal::Str(c.severity.as_str().into())));
        fields.push(("status".into(), JVal::Str(c.status.clone())));
        fields.push((
            "reads".into(),
            JVal::Arr(c.reads.iter().cloned().map(JVal::Str).collect()),
        ));
        JVal::Obj(fields)
    }

    fn ref_edge(e: &RuntimeRefEdge) -> Self {
        let mut fields = vec![
            ("from".into(), JVal::Str(e.from.clone())),
            ("member".into(), JVal::Str(e.member.clone())),
            ("slotPath".into(), JVal::Str(e.slot_path.clone())),
            ("to".into(), JVal::Str(e.to.clone())),
        ];
        if let Some(tt) = &e.target_type {
            fields.push(("targetType".into(), JVal::Str(tt.clone())));
        }
        JVal::Obj(fields)
    }

    fn to_pretty(&self, indent: usize) -> String {
        match self {
            JVal::Null => "null".into(),
            JVal::Bool(b) => b.to_string(),
            JVal::IntNum(s) => s.clone(),
            JVal::Float(f) => js_num_str(*f),
            JVal::Str(s) => json_str(s),
            JVal::Arr(items) => {
                if items.is_empty() {
                    return "[]".into();
                }
                let pad = " ".repeat(indent + 2);
                let close = " ".repeat(indent);
                let body = items
                    .iter()
                    .map(|it| format!("{pad}{}", it.to_pretty(indent + 2)))
                    .collect::<Vec<_>>()
                    .join(",\n");
                format!("[\n{body}\n{close}]")
            }
            JVal::Obj(entries) => {
                if entries.is_empty() {
                    return "{}".into();
                }
                let pad = " ".repeat(indent + 2);
                let close = " ".repeat(indent);
                let body = entries
                    .iter()
                    .map(|(k, v)| format!("{pad}{}: {}", json_str(k), v.to_pretty(indent + 2)))
                    .collect::<Vec<_>>()
                    .join(",\n");
                format!("{{\n{body}\n{close}}}")
            }
        }
    }

    fn to_compact(&self) -> String {
        match self {
            JVal::Null => "null".into(),
            JVal::Bool(b) => b.to_string(),
            JVal::IntNum(s) => s.clone(),
            JVal::Float(f) => js_num_str(*f),
            JVal::Str(s) => json_str(s),
            JVal::Arr(items) => {
                let inner = items
                    .iter()
                    .map(JVal::to_compact)
                    .collect::<Vec<_>>()
                    .join(",");
                format!("[{inner}]")
            }
            JVal::Obj(entries) => {
                let inner = entries
                    .iter()
                    .map(|(k, v)| format!("{}:{}", json_str(k), v.to_compact()))
                    .collect::<Vec<_>>()
                    .join(",");
                format!("{{{inner}}}")
            }
        }
    }
}

fn props_map<const N: usize>(items: [(&str, SchemaType); N]) -> IndexMap<String, SchemaType> {
    let mut map = IndexMap::new();
    for (k, v) in items {
        map.insert(k.to_string(), v);
    }
    map
}

fn derived_map<const N: usize>(
    items: [(&str, (&SchemaType, SchemaExpr)); N],
) -> IndexMap<String, DerivedSpec> {
    let mut map = IndexMap::new();
    for (k, (t, e)) in items {
        map.insert(k.to_string(), DerivedSpec::Typed(t.clone(), e));
    }
    map
}

fn hidden_map<const N: usize>(items: [(&str, SchemaExpr); N]) -> IndexMap<String, DerivedSpec> {
    let mut map = IndexMap::new();
    for (k, e) in items {
        map.insert(k.to_string(), DerivedSpec::Untyped(e));
    }
    map
}

fn cv_prop<'a>(cv: &'a CoreValue, key: &str) -> Option<&'a CoreValue> {
    let CoreValue::Object(entries) = cv else {
        return None;
    };
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn collect_expr_kinds_val(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::JArr(items) => {
            for it in items.iter() {
                collect_expr_kinds_val(it, out);
            }
        }
        Value::JObj(entries) => {
            for (k, val) in entries.iter() {
                if k == "e" {
                    if let Value::Str(s) = val {
                        out.insert(s.to_string());
                    }
                }
                collect_expr_kinds_val(val, out);
            }
        }
        _ => {}
    }
}

fn v_get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::JObj(es) => es.iter().find(|(k, _)| k == key).map(|(_, x)| x),
        _ => None,
    }
}

fn v_str(v: &Value) -> &str {
    match v {
        Value::Str(s) => s,
        _ => panic!("expected JSON string"),
    }
}

// ---------------- Corpus Case 1: ir_convergence_service_graph ----------------

fn run_ir_convergence_service_graph(name: &str, source_rel: &str) -> JVal {
    let decl_src = std::fs::read_to_string(source_rel).expect("read service_graph.decl");
    let decl_ir = source_to_ir(&decl_src, source_rel);
    assert!(decl_ir.ok, "source_to_ir failed");
    let decl_model = compile_model(
        decl_ir.envelope.as_ref().expect("envelope"),
        &CompileOptions::default(),
    );
    assert!(decl_model.ok, "compile_model failed");
    let decl_m = decl_model.model.expect("decl model");

    let port = Type::integer(IntOptions {
        name: Some("Port".into()),
        minimum: Some(BigInt::from(1)),
        maximum: Some(BigInt::from(65535)),
        ..Default::default()
    });
    let link_ref = Type::ref_type("Link", None, BaseOptions::default());
    let link_ref_for_rule = link_ref.clone();

    let high_replicas = diagnostic(
        "high_replicas",
        vec![DiagnosticParamSpec::new(
            "replicas",
            &Type::integer(IntOptions::default()),
        )],
        IrSeverity::Warn,
        |s| {
            tpl([
                TemplateFragment::from("replica count "),
                s.field("replicas").into(),
                " exceeds 16".into(),
            ])
        },
    );
    let self_link = diagnostic(
        "self_link",
        vec![DiagnosticParamSpec::new(
            "host",
            &Type::string(StringOptions::default()),
        )],
        IrSeverity::Error,
        |s| {
            tpl([
                TemplateFragment::from("self link on "),
                s.field("host").into(),
            ])
        },
    );

    let t_str = Type::string(StringOptions::default());
    let t_int = Type::integer(IntOptions::default());
    let t_num = Type::number(NumberOptions::default());
    let high_replicas_rule = high_replicas.clone();

    let service = Type::object_with(
        props_map([
            ("host", Type::string(StringOptions::default())),
            ("port", port),
            (
                "replicas",
                Type::defaulted(
                    &Type::integer(IntOptions {
                        minimum: Some(BigInt::from(1)),
                        ..Default::default()
                    }),
                    1i64,
                    BaseOptions::default(),
                ),
            ),
        ]),
        move |s| {
            let endpoint_tpl = tpl([
                TemplateFragment::from(&s.field("host")),
                ":".into(),
                s.field("port").into(),
            ]);
            ObjectRules {
                derived: derived_map([
                    ("endpoint", (&t_str, endpoint_tpl)),
                    (
                        "inbound_count",
                        (
                            &t_int,
                            std_fn::array::count(ctx::referrers(
                                link_ref_for_rule.clone(),
                                "target",
                            )),
                        ),
                    ),
                    ("weight", (&t_num, std_fn::float::of(s.field("replicas")))),
                ]),
                asserts: vec![assert_rule(
                    "scaled",
                    s.field("replicas").le(16),
                    Some(high_replicas_rule.call(vec![s.field("replicas")])),
                )],
                ..Default::default()
            }
        },
        ObjectOptions {
            name: Some("Service".into()),
            ..Default::default()
        },
    );

    let self_link_rule = self_link.clone();
    let link = Type::object_with(
        props_map([
            ("source", Type::ref_to(&service, BaseOptions::default())),
            ("target", Type::ref_to(&service, BaseOptions::default())),
        ]),
        move |s| ObjectRules {
            asserts: vec![assert_rule(
                "different_services",
                s.field("source").ne(s.field("target")),
                Some(self_link_rule.call(vec![s.field("source").prop("host")])),
            )],
            ..Default::default()
        },
        ObjectOptions {
            name: Some("Link".into()),
            ..Default::default()
        },
    );

    let topology = Type::object(
        props_map([
            ("services", Type::array(&service, ArrayOptions::default())),
            ("links", Type::array(&link, ArrayOptions::default())),
            (
                "big_id",
                Type::defaulted(
                    &Type::bigint(IntOptions::default()),
                    "9007199254740993".parse::<BigInt>().unwrap(),
                    BaseOptions::default(),
                ),
            ),
            (
                "ratio",
                Type::defaulted(
                    &Type::number(NumberOptions::default()),
                    6.0f64,
                    BaseOptions::default(),
                ),
            ),
        ]),
        ObjectOptions {
            name: Some("Topology".into()),
            ..Default::default()
        },
    );

    let spec = SchemaCompileInput {
        diagnostics: vec![high_replicas, self_link],
        ..SchemaCompileInput::from_root(&topology)
    };
    let schema = TypeCompiler::compile_spec(&spec, None).expect("compile service graph schema");

    let valid_json = r#"{"services":[{"host":"edge.internal","port":8443,"replicas":4},{"host":"cache.internal","port":6379,"replicas":2}],"links":[{"source":"$.services[0]","target":"$.services[1]"}]}"#;
    let self_link_json = r#"{"services":[{"host":"api.internal","port":8080,"replicas":2}],"links":[{"source":"$.services[0]","target":"$.services[0]"}]}"#;
    let warn_json =
        r#"{"services":[{"host":"api.internal","port":8080,"replicas":24}],"links":[]}"#;

    let mut inputs_valid = IndexMap::new();
    inputs_valid.insert("topology".into(), CoreInput::Json(valid_json.into()));
    let decl_valid = decl_m.validate(&inputs_valid);
    let sch_valid = schema.safe_parse_json(valid_json, None);

    let mut inputs_self = IndexMap::new();
    inputs_self.insert("topology".into(), CoreInput::Json(self_link_json.into()));
    let decl_self = decl_m.validate(&inputs_self);
    let sch_self = schema.safe_parse_json(self_link_json, None);

    let mut inputs_warn = IndexMap::new();
    inputs_warn.insert("topology".into(), CoreInput::Json(warn_json.into()));
    let decl_warn = decl_m.validate(&inputs_warn);
    let sch_warn = schema.safe_parse_json(warn_json, None);

    let diag_key =
        |d: &CoreDiagnostic| format!("{}:{}", d.code.as_deref().unwrap_or(""), d.message);
    let issue_key = |i: &SchemaIssue| format!("{}:{}", i.code.as_deref().unwrap_or(""), i.message);
    let diag_sev_key = |d: &CoreDiagnostic| {
        format!(
            "{}:{}:{}",
            d.code.as_deref().unwrap_or(""),
            d.severity.as_str(),
            d.message
        )
    };
    let issue_sev_key = |i: &SchemaIssue| {
        format!(
            "{}:{}:{}",
            i.code.as_deref().unwrap_or(""),
            i.severity.as_str(),
            i.message
        )
    };

    JVal::Obj(vec![
        ("name".into(), JVal::Str(name.into())),
        (
            "ir_valid_diags".into(),
            JVal::IntNum(TypeCompiler::validate_ir(schema.to_ir()).len().to_string()),
        ),
        (
            "compile_diags".into(),
            JVal::IntNum(schema.model().check().len().to_string()),
        ),
        (
            "valid_matches_decl".into(),
            JVal::Bool(
                decl_valid.ok == sch_valid.ok
                    && sch_valid.issues.len() == decl_valid.diagnostics.len(),
            ),
        ),
        (
            "self_link_matches_decl".into(),
            JVal::Bool(
                decl_self.ok == sch_self.ok
                    && decl_self
                        .diagnostics
                        .iter()
                        .map(diag_key)
                        .collect::<Vec<_>>()
                        .join("|")
                        == sch_self
                            .issues
                            .iter()
                            .map(issue_key)
                            .collect::<Vec<_>>()
                            .join("|"),
            ),
        ),
        (
            "warn_matches_decl".into(),
            JVal::Bool(
                decl_warn.ok == sch_warn.ok
                    && decl_warn
                        .diagnostics
                        .iter()
                        .map(diag_sev_key)
                        .collect::<Vec<_>>()
                        .join("|")
                        == sch_warn
                            .issues
                            .iter()
                            .map(issue_sev_key)
                            .collect::<Vec<_>>()
                            .join("|"),
            ),
        ),
        (
            "self_link_issues".into(),
            JVal::Arr(sch_self.issues.iter().map(JVal::issue).collect()),
        ),
        (
            "warn_issues".into(),
            JVal::Arr(sch_warn.issues.iter().map(JVal::issue).collect()),
        ),
    ])
}

// ---------------- Corpus Case 2: ir_convergence_all_20_expr_kinds ----------------

fn run_ir_convergence_all_20_expr_kinds(name: &str) -> JVal {
    let item = Type::object(
        props_map([
            ("name", Type::string(StringOptions::default())),
            ("score", Type::integer(IntOptions::default())),
        ]),
        ObjectOptions {
            name: Some("Item".into()),
            ..Default::default()
        },
    );
    let holder = Type::object(
        props_map([("target", Type::ref_to(&item, BaseOptions::default()))]),
        ObjectOptions {
            name: Some("Holder".into()),
            ..Default::default()
        },
    );
    let holder_type = Type::ref_type("Holder", None, BaseOptions::default());
    let holder_type_rule = holder_type.clone();
    let str_arm = Type::string(StringOptions::default());

    let all_exprs = Type::object_with(
        props_map([
            ("item", item.clone()),
            ("optItem", Type::optional(&item, BaseOptions::default())),
            (
                "tagVal",
                Type::union(
                    vec![
                        Type::string(StringOptions::default()),
                        Type::integer(IntOptions::default()),
                    ],
                    BaseOptions::default(),
                ),
            ),
            (
                "list",
                Type::array(
                    &Type::integer(IntOptions::default()),
                    ArrayOptions::default(),
                ),
            ),
            ("holder", holder_type),
        ]),
        move |s| {
            let tier2_spread_obj = SchemaExpr::from_ir(IrExpr::Obj(vec![
                IrObjEntry::Spread(IrExpr::Name("item".into())),
                IrObjEntry::Kv {
                    key: "extra".into(),
                    val: IrExpr::Lit(IrScalar::Bool(true)),
                },
            ]));
            let tier2_spread_arr = SchemaExpr::from_ir(IrExpr::Arr(vec![
                IrArrItem {
                    spread: true,
                    expr: IrExpr::Name("list".into()),
                },
                IrArrItem {
                    spread: false,
                    expr: IrExpr::Lit(IrScalar::Int("99".into())),
                },
            ]));
            let tier2_pattern = SchemaExpr::from_ir(IrExpr::Bin {
                op: "matches".into(),
                l: Box::new(IrExpr::Member {
                    x: Box::new(IrExpr::Name("item".into())),
                    name: "name".into(),
                    safe: false,
                }),
                r: Box::new(IrExpr::Pattern("^[a-z]+$".into())),
            });
            let tier2_qty = SchemaExpr::from_ir(IrExpr::Quantity {
                num: "500".into(),
                unit: "ms".into(),
            });

            ObjectRules {
                derived: hidden_map([
                    ("d_lit", expr::str("ok")),
                    ("d_qty", tier2_qty),
                    (
                        "d_tpl",
                        tpl([
                            TemplateFragment::from("name="),
                            s.field("item").prop("name").into(),
                        ]),
                    ),
                    ("d_ctx_path_len", std_fn::string::length(ctx::path())),
                    (
                        "d_referrers_cnt",
                        std_fn::array::count(ctx::referrers(holder_type_rule.clone(), "target")),
                    ),
                    ("d_obj_spread", tier2_spread_obj),
                    ("d_arr_spread", tier2_spread_arr),
                    (
                        "d_comp",
                        s.field("list").select(
                            |x| x.mul(2),
                            Some(|x: &SchemaExpr| x.gt(0)),
                            Some("it"),
                        ),
                    ),
                    (
                        "d_mapcomp",
                        s.field("list").to_map(
                            |x| tpl([TemplateFragment::from("k_"), x.into()]),
                            |x| x.add(1),
                            None::<fn(&SchemaExpr) -> SchemaExpr>,
                            Some("m"),
                        ),
                    ),
                    ("d_bin_un", s.field("item").prop("score").neg().add(10)),
                    (
                        "d_if",
                        s.field("item")
                            .prop("score")
                            .gt(0)
                            .if_then_else("pos", "nonpos"),
                    ),
                    (
                        "d_lambda_call",
                        std_fn::array::all(s.field("list"), |x| x.ge(0), None),
                    ),
                    (
                        "d_member_safe",
                        s.field("optItem").opt_prop("name").coalesce("absent"),
                    ),
                    ("d_index", s.field("list").at(0)),
                    (
                        "d_with",
                        s.field("item").with_patch(vec![(
                            "score".into(),
                            s.field("item").prop("score").add(1),
                        )]),
                    ),
                    ("d_pattern_match", tier2_pattern),
                    (
                        "d_match",
                        expr::match_expr(
                            s.field("tagVal"),
                            vec![
                                expr::arm(&str_arm, |v| v.clone(), None),
                                expr::otherwise(
                                    |n| tpl([TemplateFragment::from("num="), n.into()]),
                                    None,
                                ),
                            ],
                        ),
                    ),
                ]),
                asserts: vec![assert_rule(
                    "score_nonneg",
                    s.field("item").prop("score").ge(0),
                    None,
                )],
                ..Default::default()
            }
        },
        ObjectOptions {
            name: Some("AllExprs".into()),
            ..Default::default()
        },
    );

    let spec = SchemaCompileInput {
        types: props_map([("Holder", holder)]),
        ..SchemaCompileInput::from_root(&all_exprs)
    };
    let schema = TypeCompiler::compile_spec(&spec, None).expect("compile all 20 expr kinds");
    let ir_json = serialize_ir(schema.to_ir()).expect("serialize ir");
    let ir_val = read_json(&ir_json).unwrap_or_else(|_| panic!("invalid ir json"));
    let mut kinds_set = BTreeSet::new();
    collect_expr_kinds_val(&ir_val, &mut kinds_set);
    let present_kinds: Vec<String> = kinds_set.into_iter().collect();

    let payload = CoreValue::Object(vec![
        (
            "item".into(),
            CoreValue::Object(vec![
                ("name".into(), CoreValue::Str("alpha".into())),
                ("score".into(), CoreValue::Int(BigInt::from(5))),
            ]),
        ),
        ("tagVal".into(), CoreValue::Int(BigInt::from(7))),
        (
            "list".into(),
            CoreValue::Array(vec![
                CoreValue::Int(BigInt::from(1)),
                CoreValue::Int(BigInt::from(2)),
            ]),
        ),
        (
            "holder".into(),
            CoreValue::Object(vec![("target".into(), CoreValue::Str("$.item".into()))]),
        ),
    ]);
    let parsed = schema.safe_parse(payload, None);
    assert!(parsed.ok, "parsed not ok: {:?}", parsed.issues);
    let val = parsed.value.expect("parsed value");

    let prop_j = |k: &str| {
        cv_prop(&val, k)
            .map(JVal::from_core)
            .expect("missing derived field")
    };

    JVal::Obj(vec![
        ("name".into(), JVal::Str(name.into())),
        (
            "compile_diags".into(),
            JVal::IntNum(schema.model().check().len().to_string()),
        ),
        (
            "kinds_count".into(),
            JVal::IntNum(present_kinds.len().to_string()),
        ),
        (
            "present_kinds".into(),
            JVal::Arr(present_kinds.into_iter().map(JVal::Str).collect()),
        ),
        ("eval_ok".into(), JVal::Bool(parsed.ok)),
        ("d_lit".into(), prop_j("d_lit")),
        ("d_qty".into(), prop_j("d_qty")),
        ("d_tpl".into(), prop_j("d_tpl")),
        ("d_ctx_path_len".into(), prop_j("d_ctx_path_len")),
        ("d_referrers_cnt".into(), prop_j("d_referrers_cnt")),
        ("d_arr_spread".into(), prop_j("d_arr_spread")),
        ("d_comp".into(), prop_j("d_comp")),
        ("d_mapcomp".into(), prop_j("d_mapcomp")),
        ("d_bin_un".into(), prop_j("d_bin_un")),
        ("d_if".into(), prop_j("d_if")),
        ("d_lambda_call".into(), prop_j("d_lambda_call")),
        ("d_index".into(), prop_j("d_index")),
        ("d_with".into(), prop_j("d_with")),
        ("d_pattern_match".into(), prop_j("d_pattern_match")),
        ("d_match".into(), prop_j("d_match")),
    ])
}

// ---------------- Corpus Case 3: auto_vs_core_structural_parity ----------------

fn run_auto_vs_core_parity(name: &str) -> JVal {
    let host_config = Type::object(
        props_map([
            (
                "name",
                Type::string(StringOptions {
                    pattern: Some("^[a-z][a-z0-9-]{1,15}$".into()),
                    ..Default::default()
                }),
            ),
            (
                "port",
                Type::integer(IntOptions {
                    minimum: Some(BigInt::from(1)),
                    maximum: Some(BigInt::from(65535)),
                    ..Default::default()
                }),
            ),
            (
                "tags",
                Type::array(
                    &Type::string(StringOptions::default()),
                    ArrayOptions {
                        min_items: Some(1),
                        max_items: Some(3),
                        ..Default::default()
                    },
                ),
            ),
            (
                "labels",
                Type::map(
                    &Type::string(StringOptions::default()),
                    &Type::string(StringOptions::default()),
                    BaseOptions::default(),
                ),
            ),
            (
                "mode",
                Type::enum_values(["dev", "prod"], BaseOptions::default()),
            ),
            (
                "note",
                Type::nullable(&Type::string(StringOptions::default()), None),
            ),
            (
                "alias",
                Type::optional(
                    &Type::string(StringOptions::default()),
                    BaseOptions::default(),
                ),
            ),
        ]),
        ObjectOptions {
            name: Some("HostConfig".into()),
            ..Default::default()
        },
    );
    let compiled = TypeCompiler::compile(&host_config, None).expect("compile HostConfig");

    enum Payload {
        Obj(CoreValue),
        Json(&'static str),
    }

    let cases: [(&str, Payload); 6] = [
        (
            "valid",
            Payload::Obj(CoreValue::Object(vec![
                ("name".into(), CoreValue::Str("api-01".into())),
                ("port".into(), CoreValue::Int(BigInt::from(8443))),
                (
                    "tags".into(),
                    CoreValue::Array(vec![CoreValue::Str("edge".into())]),
                ),
                (
                    "labels".into(),
                    CoreValue::Object(vec![("env".into(), CoreValue::Str("prod".into()))]),
                ),
                ("mode".into(), CoreValue::Str("prod".into())),
                ("note".into(), CoreValue::Null),
            ])),
        ),
        (
            "missing_required",
            Payload::Obj(CoreValue::Object(vec![
                ("port".into(), CoreValue::Int(BigInt::from(8443))),
                (
                    "tags".into(),
                    CoreValue::Array(vec![CoreValue::Str("edge".into())]),
                ),
                ("labels".into(), CoreValue::Object(vec![])),
                ("mode".into(), CoreValue::Str("dev".into())),
                ("note".into(), CoreValue::Str("ok".into())),
            ])),
        ),
        (
            "extra_field",
            Payload::Obj(CoreValue::Object(vec![
                ("name".into(), CoreValue::Str("api-01".into())),
                ("port".into(), CoreValue::Int(BigInt::from(8443))),
                (
                    "tags".into(),
                    CoreValue::Array(vec![CoreValue::Str("edge".into())]),
                ),
                ("labels".into(), CoreValue::Object(vec![])),
                ("mode".into(), CoreValue::Str("dev".into())),
                ("note".into(), CoreValue::Null),
                ("unknown".into(), CoreValue::Int(BigInt::from(1))),
            ])),
        ),
        (
            "pattern_and_range",
            Payload::Obj(CoreValue::Object(vec![
                ("name".into(), CoreValue::Str("INVALID".into())),
                ("port".into(), CoreValue::Int(BigInt::from(70000))),
                ("tags".into(), CoreValue::Array(vec![])),
                ("labels".into(), CoreValue::Object(vec![])),
                ("mode".into(), CoreValue::Str("staging".into())),
                ("note".into(), CoreValue::Int(BigInt::from(123))),
            ])),
        ),
        ("malformed_json", Payload::Json("{bad")),
        (
            "unsafe_int_json",
            Payload::Json(
                r#"{"name":"api-01","port":9007199254740993,"tags":["a"],"labels":{},"mode":"dev","note":null}"#,
            ),
        ),
    ];

    let auto_opts = ParseOptions {
        engine_mode: Some(EngineMode::Auto),
    };
    let core_opts = ParseOptions {
        engine_mode: Some(EngineMode::Core),
    };
    let mut results = Vec::new();
    let mut all_match_core = true;

    for (label, payload) in &cases {
        let (auto_res, core_res) = match payload {
            Payload::Json(s) => (
                compiled.safe_parse_json(s, Some(&auto_opts)),
                compiled.safe_parse_json(s, Some(&core_opts)),
            ),
            Payload::Obj(v) => (
                compiled.safe_parse(v.clone(), Some(&auto_opts)),
                compiled.safe_parse(v.clone(), Some(&core_opts)),
            ),
        };
        let same = JVal::outcome(&auto_res).to_compact() == JVal::outcome(&core_res).to_compact();
        if !same {
            all_match_core = false;
        }
        results.push(JVal::Obj(vec![
            ("label".into(), JVal::Str((*label).into())),
            ("matches_core".into(), JVal::Bool(same)),
            ("ok".into(), JVal::Bool(auto_res.ok)),
            (
                "issues".into(),
                JVal::Arr(auto_res.issues.iter().map(JVal::issue).collect()),
            ),
        ]));
    }

    JVal::Obj(vec![
        ("name".into(), JVal::Str(name.into())),
        (
            "is_pure_structural".into(),
            JVal::Bool(compiled.is_pure_structural),
        ),
        ("all_match_core".into(), JVal::Bool(all_match_core)),
        ("results".into(), JVal::Arr(results)),
    ])
}

// ---------------- Corpus Case 4: boundary_precision ----------------

fn run_boundary_precision(name: &str) -> JVal {
    let boundary = Type::object(
        props_map([
            (
                "host",
                Type::string(StringOptions {
                    description: Some("Service hostname".into()),
                    ..Default::default()
                }),
            ),
            (
                "opt",
                Type::optional(
                    &Type::string(StringOptions::default()),
                    BaseOptions::default(),
                ),
            ),
            (
                "nullable",
                Type::nullable(&Type::string(StringOptions::default()), None),
            ),
            (
                "dfltLit",
                Type::defaulted(
                    &Type::string(StringOptions::default()),
                    "auto",
                    BaseOptions::default(),
                ),
            ),
            (
                "dfltExpr",
                Type::defaulted(
                    &Type::string(StringOptions::default()),
                    expr::name("host"),
                    BaseOptions::default(),
                ),
            ),
            (
                "big",
                Type::bigint(IntOptions {
                    description: Some("64-bit trace ID".into()),
                    ..Default::default()
                }),
            ),
            ("intField", Type::integer(IntOptions::default())),
            ("ratio", Type::number(NumberOptions::default())),
            (
                "timeout",
                Type::quantity(
                    "Time",
                    BaseOptions {
                        deprecated: true,
                        ..Default::default()
                    },
                ),
            ),
        ]),
        ObjectOptions {
            name: Some("Boundary".into()),
            description: Some("Boundary precision schema".into()),
            ..Default::default()
        },
    );
    let compiled = TypeCompiler::compile(&boundary, None).expect("compile Boundary");

    let ok_json = r#"{"host":"db.internal","nullable":null,"big":9007199254740993,"intField":42,"ratio":6,"timeout":{"value":1500,"unit":"ms"}}"#;
    let ok_parsed = compiled.parse_json(ok_json, None).expect("ok_json");
    let has_opt_key = cv_prop(&ok_parsed, "opt").is_some();

    let float_lexeme_json = r#"{"host":"db.internal","nullable":null,"big":9007199254740993,"intField":6.0,"ratio":1.5,"timeout":{"value":1,"unit":"s"}}"#;
    let float_for_int = compiled.safe_parse_json(float_lexeme_json, None);

    let bad_unit = compiled.safe_parse(
        CoreValue::Object(vec![
            ("host".into(), CoreValue::Str("db.internal".into())),
            ("nullable".into(), CoreValue::Str("set".into())),
            ("big".into(), CoreValue::Int(BigInt::from(1))),
            ("intField".into(), CoreValue::Int(BigInt::from(1))),
            ("ratio".into(), CoreValue::Float(1.5)),
            (
                "timeout".into(),
                CoreValue::Object(vec![
                    ("value".into(), CoreValue::Float(5.0)),
                    ("unit".into(), CoreValue::Str("m".into())),
                ]),
            ),
        ]),
        None,
    );

    let js_export = to_json_schema(&compiled, None).expect("to_json_schema");
    let ir_str = serialize_ir(&normalize_envelope(compiled.to_ir())).expect("serialize_ir");

    let big_str = match cv_prop(&ok_parsed, "big") {
        Some(CoreValue::Int(i)) => i.to_string(),
        other => panic!("expected big int, got {other:?}"),
    };
    let b_def = cv_prop(&js_export.schema, "$defs").and_then(|d| cv_prop(d, "Boundary"));
    let js_doc = b_def
        .and_then(|d| cv_prop(d, "description"))
        .map(JVal::from_core)
        .unwrap_or(JVal::Null);
    let js_dep = b_def
        .and_then(|d| cv_prop(d, "properties"))
        .and_then(|p| cv_prop(p, "timeout"))
        .and_then(|t| cv_prop(t, "deprecated"))
        .map(JVal::from_core)
        .unwrap_or(JVal::Null);

    JVal::Obj(vec![
        ("name".into(), JVal::Str(name.into())),
        ("ok".into(), JVal::Bool(true)),
        ("has_opt_key".into(), JVal::Bool(has_opt_key)),
        (
            "nullable".into(),
            cv_prop(&ok_parsed, "nullable")
                .map(JVal::from_core)
                .unwrap_or(JVal::Null),
        ),
        (
            "dflt_lit".into(),
            JVal::from_core(cv_prop(&ok_parsed, "dfltLit").unwrap()),
        ),
        (
            "dflt_expr".into(),
            JVal::from_core(cv_prop(&ok_parsed, "dfltExpr").unwrap()),
        ),
        ("big_str".into(), JVal::Str(big_str)),
        (
            "ratio_from_int_lexeme".into(),
            JVal::from_core(cv_prop(&ok_parsed, "ratio").unwrap()),
        ),
        (
            "timeout_normalized".into(),
            JVal::from_core(cv_prop(&ok_parsed, "timeout").unwrap()),
        ),
        ("float_for_int_ok".into(), JVal::Bool(float_for_int.ok)),
        (
            "float_for_int_codes".into(),
            JVal::Arr(
                float_for_int
                    .issues
                    .iter()
                    .filter_map(|i| i.code.as_ref().map(|c| JVal::Str(c.clone())))
                    .collect(),
            ),
        ),
        ("bad_unit_ok".into(), JVal::Bool(bad_unit.ok)),
        (
            "bad_unit_codes".into(),
            JVal::Arr(
                bad_unit
                    .issues
                    .iter()
                    .filter_map(|i| i.code.as_ref().map(|c| JVal::Str(c.clone())))
                    .collect(),
            ),
        ),
        (
            "has_doc_annotation".into(),
            JVal::Bool(ir_str.contains("\"Service hostname\"")),
        ),
        (
            "has_deprecated_annotation".into(),
            JVal::Bool(ir_str.contains("\"deprecated\"")),
        ),
        ("json_schema_doc".into(), js_doc),
        ("json_schema_deprecated".into(), js_dep),
    ])
}

// ---------------- Corpus Case 5 & 8 shared helper: service graph ----------------

fn build_service_graph_schema() -> CompiledSchema {
    let link_ref = Type::ref_type("Link", None, BaseOptions::default());
    let link_ref_rule = link_ref.clone();
    let unused_warn = diagnostic(
        "unused_service",
        vec![DiagnosticParamSpec::new(
            "host",
            &Type::string(StringOptions::default()),
        )],
        IrSeverity::Warn,
        |s| {
            tpl([
                TemplateFragment::from("service "),
                s.field("host").into(),
                " has zero inbound links".into(),
            ])
        },
    );
    let unused_warn_rule = unused_warn.clone();
    let t_str = Type::string(StringOptions::default());

    let service = Type::object_with(
        props_map([
            ("host", Type::string(StringOptions::default())),
            (
                "port",
                Type::integer(IntOptions {
                    minimum: Some(BigInt::from(1)),
                    maximum: Some(BigInt::from(65535)),
                    ..Default::default()
                }),
            ),
            (
                "tls",
                Type::defaulted(
                    &Type::boolean(BaseOptions::default()),
                    false,
                    BaseOptions::default(),
                ),
            ),
        ]),
        move |s| {
            let https_tpl = tpl([
                TemplateFragment::from("https://"),
                s.field("host").into(),
                ":".into(),
                s.field("port").into(),
            ]);
            let http_tpl = tpl([
                TemplateFragment::from("http://"),
                s.field("host").into(),
                ":".into(),
                s.field("port").into(),
            ]);
            let slug_tpl = tpl([
                TemplateFragment::from(&s.field("host")),
                ":".into(),
                s.field("port").into(),
            ]);
            ObjectRules {
                derived: derived_map([(
                    "url",
                    (&t_str, s.field("tls").if_then_else(https_tpl, http_tpl)),
                )]),
                hidden: hidden_map([("_slug", slug_tpl)]),
                asserts: vec![assert_rule(
                    "referenced",
                    std_fn::array::count(ctx::referrers(link_ref_rule.clone(), "target")).ge(1),
                    Some(unused_warn_rule.call(vec![s.field("host")])),
                )],
                when: vec![when_rule(
                    s.field("tls").eq(true),
                    vec![assert_rule(
                        "tls_port",
                        s.field("port").ne(80),
                        Some(AssertTail::message(
                            "TLS service must not listen on plaintext port 80",
                        )),
                    )],
                )],
            }
        },
        ObjectOptions {
            name: Some("Service".into()),
            ..Default::default()
        },
    );

    let link = Type::object_with(
        props_map([
            ("source", Type::ref_to(&service, BaseOptions::default())),
            ("target", Type::ref_to(&service, BaseOptions::default())),
        ]),
        |s| ObjectRules {
            asserts: vec![assert_rule(
                "no_self_loop",
                s.field("source").ne(s.field("target")),
                Some(AssertTail::message("self-loop disallowed")),
            )],
            ..Default::default()
        },
        ObjectOptions {
            name: Some("Link".into()),
            ..Default::default()
        },
    );

    let topology = Type::object(
        props_map([
            (
                "services",
                Type::map(
                    &Type::string(StringOptions::default()),
                    &service,
                    BaseOptions::default(),
                ),
            ),
            ("links", Type::array(&link, ArrayOptions::default())),
        ]),
        ObjectOptions {
            name: Some("Topology".into()),
            ..Default::default()
        },
    );

    let spec = SchemaCompileInput {
        diagnostics: vec![unused_warn],
        ..SchemaCompileInput::from_root(&topology)
    };
    TypeCompiler::compile_spec(&spec, None).expect("compile ServiceGraph")
}

fn sg_link(src: &str, dst: &str) -> CoreValue {
    CoreValue::Object(vec![
        ("source".into(), CoreValue::Str(src.into())),
        ("target".into(), CoreValue::Str(dst.into())),
    ])
}

fn sg_service(
    host: &str,
    port: i64,
    tls: Option<bool>,
    extra: Vec<(&str, CoreValue)>,
) -> CoreValue {
    let mut entries = vec![
        ("host".into(), CoreValue::Str(host.into())),
        ("port".into(), CoreValue::Int(BigInt::from(port))),
    ];
    if let Some(b) = tls {
        entries.push(("tls".into(), CoreValue::Bool(b)));
    }
    for (k, v) in extra {
        entries.push((k.into(), v));
    }
    CoreValue::Object(entries)
}

fn sg_root(svcs: Vec<(&str, CoreValue)>, links: Vec<CoreValue>) -> CoreValue {
    CoreValue::Object(vec![
        (
            "services".into(),
            CoreValue::Object(svcs.into_iter().map(|(k, v)| (k.into(), v)).collect()),
        ),
        ("links".into(), CoreValue::Array(links)),
    ])
}

fn run_service_graph_validation(name: &str) -> JVal {
    let compiled = build_service_graph_schema();

    let cycle_valid = compiled.safe_parse(
        sg_root(
            vec![
                ("api", sg_service("api.local", 8443, Some(true), vec![])),
                ("db", sg_service("db.local", 5432, None, vec![])),
            ],
            vec![
                sg_link("$.services[\"api\"]", "$.services[\"db\"]"),
                sg_link("$.services[\"db\"]", "$.services[\"api\"]"),
            ],
        ),
        None,
    );
    let resolved_target_host = if let Some(val) = &cycle_valid.value {
        let target_path = cv_prop(val, "links")
            .and_then(|v| match v {
                CoreValue::Array(items) => items.first(),
                _ => None,
            })
            .and_then(|l| cv_prop(l, "target"))
            .and_then(|t| match t {
                CoreValue::Str(s) => Some(s.as_str()),
                _ => None,
            });
        target_path
            .and_then(|p| resolve_ref_raw(val, p))
            .and_then(|svc| cv_prop(svc, "host"))
            .map(JVal::from_core)
            .unwrap_or(JVal::Null)
    } else {
        JVal::Null
    };

    let unref_payload = sg_root(
        vec![
            ("api", sg_service("api.local", 8080, None, vec![])),
            ("db", sg_service("db.local", 5432, None, vec![])),
        ],
        vec![sg_link("$.services[\"api\"]", "$.services[\"db\"]")],
    );
    let unref_warn = compiled.safe_parse(unref_payload.clone(), None);

    let dangling_ref = compiled.safe_parse(
        sg_root(
            vec![("api", sg_service("api.local", 8080, None, vec![]))],
            vec![sg_link("$.services[\"api\"]", "$.services[\"missing\"]")],
        ),
        None,
    );

    let wrong_type_ref = compiled.safe_parse(
        sg_root(
            vec![("api", sg_service("api.local", 8080, None, vec![]))],
            vec![sg_link("$.services[\"api\"]", "$.links[0]")],
        ),
        None,
    );

    let self_and_tls = compiled.safe_parse(
        sg_root(
            vec![("api", sg_service("api.local", 80, Some(true), vec![]))],
            vec![sg_link("$.services[\"api\"]", "$.services[\"api\"]")],
        ),
        None,
    );

    let derived_mismatch = compiled.safe_parse(
        sg_root(
            vec![(
                "api",
                sg_service(
                    "api.local",
                    8080,
                    None,
                    vec![("url", CoreValue::Str("http://wrong:8080".into()))],
                ),
            )],
            vec![sg_link("$.services[\"api\"]", "$.services[\"api\"]")],
        ),
        None,
    );

    let hidden_supplied = compiled.safe_parse(
        sg_root(
            vec![(
                "api",
                sg_service(
                    "api.local",
                    8080,
                    None,
                    vec![("_slug", CoreValue::Str("leak".into()))],
                ),
            )],
            vec![],
        ),
        None,
    );

    let strict_std = compiled.with_standard_options(StandardOptions { fail_on_warn: true });
    let std_blocked = match strict_std.standard_validate(unref_payload) {
        StandardResult::Failure(issues) => !issues.is_empty(),
        StandardResult::Success(_) => false,
    };

    JVal::Obj(vec![
        ("name".into(), JVal::Str(name.into())),
        ("cycle_ok".into(), JVal::Bool(cycle_valid.ok)),
        (
            "cycle_warnings".into(),
            JVal::IntNum(cycle_valid.warnings.len().to_string()),
        ),
        ("resolved_target_host".into(), resolved_target_host),
        ("unref_ok".into(), JVal::Bool(unref_warn.ok)),
        (
            "unref_warnings".into(),
            JVal::Arr(unref_warn.warnings.iter().map(JVal::issue).collect()),
        ),
        ("dangling_ok".into(), JVal::Bool(dangling_ref.ok)),
        (
            "dangling_issues".into(),
            JVal::Arr(dangling_ref.issues.iter().map(JVal::issue).collect()),
        ),
        ("wrong_type_ok".into(), JVal::Bool(wrong_type_ref.ok)),
        (
            "wrong_type_issues".into(),
            JVal::Arr(wrong_type_ref.issues.iter().map(JVal::issue).collect()),
        ),
        ("self_tls_ok".into(), JVal::Bool(self_and_tls.ok)),
        (
            "self_tls_issues".into(),
            JVal::Arr(self_and_tls.issues.iter().map(JVal::issue).collect()),
        ),
        (
            "derived_mismatch_codes".into(),
            JVal::Arr(
                derived_mismatch
                    .issues
                    .iter()
                    .filter_map(|i| i.code.as_ref().map(|c| JVal::Str(c.clone())))
                    .collect(),
            ),
        ),
        (
            "hidden_supplied_codes".into(),
            JVal::Arr(
                hidden_supplied
                    .issues
                    .iter()
                    .filter_map(|i| i.code.as_ref().map(|c| JVal::Str(c.clone())))
                    .collect(),
            ),
        ),
        ("fail_on_warn_has_issues".into(), JVal::Bool(std_blocked)),
    ])
}

// ---------------- Corpus Case 6: json_schema_interop ----------------

fn uniq_loss_kinds(losses: &[SchemaLoss]) -> Vec<String> {
    let mut out = Vec::new();
    for l in losses {
        let s = l.kind.as_str().to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

fn cv_str_array(cv: Option<&CoreValue>) -> Vec<JVal> {
    let Some(CoreValue::Array(items)) = cv else {
        return Vec::new();
    };
    items.iter().map(JVal::from_core).collect()
}

fn run_json_schema_roundtrip_and_losses(name: &str) -> JVal {
    let link_ref = Type::ref_type("Link", None, BaseOptions::default());
    let t_str = Type::string(StringOptions::default());
    let target = Type::object_with(
        props_map([
            (
                "name",
                Type::string(StringOptions {
                    description: Some("Target name".into()),
                    ..Default::default()
                }),
            ),
            (
                "port",
                Type::integer(IntOptions {
                    minimum: Some(BigInt::from(1)),
                    maximum: Some(BigInt::from(65535)),
                    ..Default::default()
                }),
            ),
            ("count", Type::integer(IntOptions::default())),
            ("tags", Type::uint(UintOptions::default())),
            ("latency", Type::quantity("Time", BaseOptions::default())),
            (
                "dfltDyn",
                Type::defaulted(
                    &Type::string(StringOptions::default()),
                    tpl([TemplateFragment::from("node-"), expr::name("name").into()]),
                    BaseOptions::default(),
                ),
            ),
        ]),
        move |s| {
            let label_tpl = tpl([
                TemplateFragment::from(&s.field("name")),
                ":".into(),
                s.field("port").into(),
            ]);
            ObjectRules {
                derived: derived_map([("label", (&t_str, label_tpl))]),
                hidden: hidden_map([("_secret", expr::str("hidden"))]),
                asserts: vec![assert_rule(
                    "nonempty_name",
                    std_fn::string::length(s.field("name")).ge(1),
                    None,
                )],
                when: vec![when_rule(
                    s.field("port").eq(443),
                    vec![assert_rule("prod_name", s.field("name").ne("dev"), None)],
                )],
            }
        },
        ObjectOptions {
            name: Some("Target".into()),
            ..Default::default()
        },
    );

    let link = Type::object(
        props_map([("refTo", Type::ref_to(&target, BaseOptions::default()))]),
        ObjectOptions {
            name: Some("Link".into()),
            ..Default::default()
        },
    );

    let root = Type::object(
        props_map([
            ("items", Type::array(&target, ArrayOptions::default())),
            ("links", Type::array(&link, ArrayOptions::default())),
            (
                "refsBack",
                Type::defaulted(
                    &Type::integer(IntOptions::default()),
                    std_fn::array::count(ctx::referrers(link_ref, "refTo")),
                    BaseOptions::default(),
                ),
            ),
        ]),
        ObjectOptions {
            name: Some("Root".into()),
            ..Default::default()
        },
    );

    let compiled = TypeCompiler::compile(&root, None).expect("compile json schema roundtrip");
    let input_js = to_json_schema(
        &compiled,
        Some(&ToJsonSchemaOptions {
            boundary: ExportBoundary::Input,
            loss_policy: LossPolicy::Report,
            ..Default::default()
        }),
    )
    .expect("input_js");
    let output_js = to_json_schema(
        &compiled,
        Some(&ToJsonSchemaOptions {
            boundary: ExportBoundary::Output,
            loss_policy: LossPolicy::Report,
            ..Default::default()
        }),
    )
    .expect("output_js");
    let str_int_js = to_json_schema(
        &compiled,
        Some(&ToJsonSchemaOptions {
            boundary: ExportBoundary::Input,
            loss_policy: LossPolicy::Report,
            bigint_json: BigintJsonMode::StringPattern,
            ..Default::default()
        }),
    )
    .expect("str_int_js");

    let strict_threw = to_json_schema(
        &compiled,
        Some(&ToJsonSchemaOptions {
            loss_policy: LossPolicy::Strict,
            ..Default::default()
        }),
    )
    .is_err();

    let embedded = to_json_schema(
        &compiled,
        Some(&ToJsonSchemaOptions {
            loss_policy: LossPolicy::Embed,
            ..Default::default()
        }),
    )
    .expect("embedded");
    let back = from_json_schema(&embedded.schema, None).expect("from_json_schema embedded");
    let orig_norm = serialize_ir(&normalize_envelope(compiled.to_ir())).expect("orig_norm");
    let back_norm = serialize_ir(&normalize_envelope(back.model.envelope())).expect("back_norm");

    let sample_json = r#"{"items":[{"name":"dev","port":443,"count":10,"tags":2,"latency":{"value":25,"unit":"ms"}}],"links":[{"refTo":"$.items[0]"}]}"#;
    let orig_val = compiled.safe_parse_json(sample_json, None);
    let mut back_inputs = IndexMap::new();
    back_inputs.insert("__value".into(), CoreInput::Json(sample_json.into()));
    let back_val = back.model.validate(&back_inputs);

    let bundle = export_hybrid_bundle(&compiled, None).expect("hybrid bundle");

    let target_def = cv_prop(&input_js.schema, "$defs").and_then(|d| cv_prop(d, "Target"));
    let target_def_out = cv_prop(&output_js.schema, "$defs").and_then(|d| cv_prop(d, "Target"));
    let target_props = target_def.and_then(|t| cv_prop(t, "properties"));

    let loss_kinds = uniq_loss_kinds(&input_js.losses);
    let str_loss_kinds = uniq_loss_kinds(&str_int_js.losses);

    let diag_key =
        |d: &CoreDiagnostic| format!("{}:{}", d.code.as_deref().unwrap_or(""), d.message);
    let issue_key = |i: &SchemaIssue| format!("{}:{}", i.code.as_deref().unwrap_or(""), i.message);
    let embed_eval_matches = orig_val.ok == back_val.ok
        && orig_val
            .issues
            .iter()
            .map(issue_key)
            .collect::<Vec<_>>()
            .join("|")
            == back_val
                .diagnostics
                .iter()
                .map(diag_key)
                .collect::<Vec<_>>()
                .join("|");

    let hybrid_bundle_matches = serialize_ir(&bundle.ir).ok()
        == serialize_ir(compiled.to_ir()).ok()
        && cv_prop(&bundle.json_schema, "x-decl-version") == Some(&CoreValue::Str("1.0".into()));

    JVal::Obj(vec![
        ("name".into(), JVal::Str(name.into())),
        (
            "schema_uri".into(),
            cv_prop(&input_js.schema, "$schema")
                .map(JVal::from_core)
                .unwrap_or(JVal::Null),
        ),
        (
            "fidelity".into(),
            JVal::Str(input_js.fidelity.as_str().into()),
        ),
        (
            "input_derived_read_only".into(),
            target_props
                .and_then(|p| cv_prop(p, "label"))
                .and_then(|l| cv_prop(l, "readOnly"))
                .map(JVal::from_core)
                .unwrap_or(JVal::Bool(false)),
        ),
        (
            "input_required".into(),
            JVal::Arr(cv_str_array(
                target_def.and_then(|t| cv_prop(t, "required")),
            )),
        ),
        (
            "output_required".into(),
            JVal::Arr(cv_str_array(
                target_def_out.and_then(|t| cv_prop(t, "required")),
            )),
        ),
        (
            "hidden_omitted".into(),
            JVal::Bool(target_props.and_then(|p| cv_prop(p, "_secret")).is_none()),
        ),
        (
            "loss_kinds".into(),
            JVal::Arr(loss_kinds.iter().cloned().map(JVal::Str).collect()),
        ),
        (
            "string_pattern_eliminates_int64".into(),
            JVal::Bool(
                loss_kinds.iter().any(|k| k == "int64_precision")
                    && !str_loss_kinds.iter().any(|k| k == "int64_precision"),
            ),
        ),
        ("strict_threw".into(), JVal::Bool(strict_threw)),
        (
            "embed_roundtrip_fidelity".into(),
            JVal::Str(back.fidelity.as_str().into()),
        ),
        (
            "embed_roundtrip_losses".into(),
            JVal::IntNum(back.losses.len().to_string()),
        ),
        (
            "embed_ir_identical".into(),
            JVal::Bool(orig_norm == back_norm),
        ),
        ("embed_eval_matches".into(), JVal::Bool(embed_eval_matches)),
        (
            "hybrid_bundle_matches".into(),
            JVal::Bool(hybrid_bundle_matches),
        ),
    ])
}

// ---------------- Corpus Case 7: json_schema_foreign_import ----------------

fn run_json_schema_foreign_import(name: &str) -> JVal {
    let pure_foreign = CoreValue::Object(vec![
        (
            "$schema".into(),
            CoreValue::Str(DRAFT_2020_12_SCHEMA_URI.into()),
        ),
        ("type".into(), CoreValue::Str("object".into())),
        (
            "properties".into(),
            CoreValue::Object(vec![
                (
                    "name".into(),
                    CoreValue::Object(vec![
                        ("type".into(), CoreValue::Str("string".into())),
                        ("pattern".into(), CoreValue::Str("^[a-z]+$".into())),
                        ("minLength".into(), CoreValue::Int(BigInt::from(2))),
                    ]),
                ),
                (
                    "port".into(),
                    CoreValue::Object(vec![
                        ("type".into(), CoreValue::Str("integer".into())),
                        ("minimum".into(), CoreValue::Int(BigInt::from(1))),
                        ("maximum".into(), CoreValue::Int(BigInt::from(65535))),
                    ]),
                ),
                (
                    "role".into(),
                    CoreValue::Object(vec![(
                        "enum".into(),
                        CoreValue::Array(vec![
                            CoreValue::Str("admin".into()),
                            CoreValue::Str("user".into()),
                        ]),
                    )]),
                ),
                (
                    "tls".into(),
                    CoreValue::Object(vec![
                        ("type".into(), CoreValue::Str("boolean".into())),
                        ("default".into(), CoreValue::Bool(true)),
                    ]),
                ),
            ]),
        ),
        (
            "required".into(),
            CoreValue::Array(vec![
                CoreValue::Str("name".into()),
                CoreValue::Str("port".into()),
            ]),
        ),
        ("additionalProperties".into(), CoreValue::Bool(false)),
    ]);

    let pure_res = from_json_schema(&pure_foreign, None).expect("pure_res");
    let mut pure_ok_in = IndexMap::new();
    pure_ok_in.insert(
        "__value".into(),
        CoreInput::Json(r#"{"name":"api","port":443}"#.into()),
    );
    let pure_ok = pure_res.model.validate(&pure_ok_in);

    let mut pure_bad_in = IndexMap::new();
    pure_bad_in.insert(
        "__value".into(),
        CoreInput::Json(r#"{"name":"a","port":90000,"role":"guest"}"#.into()),
    );
    let pure_bad = pure_res.model.validate(&pure_bad_in);

    let lossy_foreign = CoreValue::Object(vec![
        (
            "$schema".into(),
            CoreValue::Str(DRAFT_2020_12_SCHEMA_URI.into()),
        ),
        ("type".into(), CoreValue::Str("object".into())),
        (
            "properties".into(),
            CoreValue::Object(vec![
                (
                    "badRegex".into(),
                    CoreValue::Object(vec![
                        ("type".into(), CoreValue::Str("string".into())),
                        ("pattern".into(), CoreValue::Str(r"^(?=foo)\1+$".into())),
                    ]),
                ),
                (
                    "choice".into(),
                    CoreValue::Object(vec![(
                        "oneOf".into(),
                        CoreValue::Array(vec![
                            CoreValue::Object(vec![(
                                "type".into(),
                                CoreValue::Str("string".into()),
                            )]),
                            CoreValue::Object(vec![(
                                "type".into(),
                                CoreValue::Str("integer".into()),
                            )]),
                        ]),
                    )]),
                ),
                (
                    "guarded".into(),
                    CoreValue::Object(vec![
                        (
                            "if".into(),
                            CoreValue::Object(vec![(
                                "type".into(),
                                CoreValue::Str("string".into()),
                            )]),
                        ),
                        (
                            "then".into(),
                            CoreValue::Object(vec![(
                                "minLength".into(),
                                CoreValue::Int(BigInt::from(2)),
                            )]),
                        ),
                    ]),
                ),
                (
                    "disallowed".into(),
                    CoreValue::Object(vec![(
                        "not".into(),
                        CoreValue::Object(vec![("type".into(), CoreValue::Str("null".into()))]),
                    )]),
                ),
            ]),
        ),
        (
            "required".into(),
            CoreValue::Array(vec![CoreValue::Str("badRegex".into())]),
        ),
    ]);

    let lossy_res = from_json_schema(
        &lossy_foreign,
        Some(&FromJsonSchemaOptions {
            loss_policy: LossPolicy::Report,
            ..Default::default()
        }),
    )
    .expect("lossy_res");

    let (strict_threw, strict_kinds) = match from_json_schema(
        &lossy_foreign,
        Some(&FromJsonSchemaOptions {
            loss_policy: LossPolicy::Strict,
            ..Default::default()
        }),
    ) {
        Err(err) => (
            true,
            err.losses
                .iter()
                .map(|l| l.kind.as_str().to_string())
                .collect(),
        ),
        Ok(_) => (false, Vec::new()),
    };

    JVal::Obj(vec![
        ("name".into(), JVal::Str(name.into())),
        (
            "pure_fidelity".into(),
            JVal::Str(pure_res.fidelity.as_str().into()),
        ),
        (
            "pure_losses".into(),
            JVal::IntNum(pure_res.losses.len().to_string()),
        ),
        ("pure_ok".into(), JVal::Bool(pure_ok.ok)),
        ("pure_bad_ok".into(), JVal::Bool(pure_bad.ok)),
        (
            "pure_bad_count".into(),
            JVal::IntNum(pure_bad.diagnostics.len().to_string()),
        ),
        (
            "lossy_fidelity".into(),
            JVal::Str(lossy_res.fidelity.as_str().into()),
        ),
        (
            "lossy_losses".into(),
            JVal::Arr(lossy_res.losses.iter().map(JVal::loss).collect()),
        ),
        ("strict_threw".into(), JVal::Bool(strict_threw)),
        (
            "strict_kinds".into(),
            JVal::Arr(strict_kinds.into_iter().map(JVal::Str).collect()),
        ),
    ])
}

// ---------------- Corpus Case 8: dependency_graphs ----------------

fn run_dependency_graphs(name: &str) -> JVal {
    let compiled = build_service_graph_schema();
    let static_graph = compiled.dependencies();
    let link_target_dependents = compiled.dependents_of("Link.target", true);
    let referenced_deps = compiled.deps_of("Service#referenced", true);
    let service_url_deps = compiled.deps_of("Service.url", false);

    let tls_on_trace = compiled.trace_dependencies_json(
        r#"{"services":{"api":{"host":"api.local","port":80,"tls":true},"db":{"host":"db.local","port":5432,"tls":false}},"links":[{"source":"$.services[\"api\"]","target":"$.services[\"db\"]"}]}"#,
    );
    let tls_off_trace = compiled.trace_dependencies_json(
        r#"{"services":{"api":{"host":"api.local","port":80,"tls":false},"db":{"host":"db.local","port":5432,"tls":false}},"links":[{"source":"$.services[\"api\"]","target":"$.services[\"db\"]"}]}"#,
    );

    let inbound_db = tls_on_trace
        .inbound_refs
        .get("$.services[\"db\"]")
        .map(|edges| edges.iter().map(JVal::ref_edge).collect())
        .unwrap_or_default();
    let rev_db_port = tls_on_trace
        .reverse
        .get("$.services[\"db\"].port")
        .map(|v| v.iter().cloned().map(JVal::Str).collect())
        .unwrap_or_default();
    let rev_api_port = tls_on_trace
        .reverse
        .get("$.services[\"api\"].port")
        .map(|v| v.iter().cloned().map(JVal::Str).collect())
        .unwrap_or_default();
    let skipped = tls_off_trace
        .constraints
        .iter()
        .find(|ct| ct.instance == "$.services[\"api\"]" && ct.name == "tls_port")
        .map(JVal::constraint_status)
        .unwrap_or(JVal::Null);

    JVal::Obj(vec![
        ("name".into(), JVal::Str(name.into())),
        (
            "static_has_referrers_edge".into(),
            JVal::Bool(
                link_target_dependents
                    .iter()
                    .any(|s| s == "Service#referenced"),
            ),
        ),
        (
            "link_target_dependents_transitive".into(),
            JVal::Arr(link_target_dependents.into_iter().map(JVal::Str).collect()),
        ),
        (
            "service_referenced_deps_transitive".into(),
            JVal::Arr(referenced_deps.into_iter().map(JVal::Str).collect()),
        ),
        (
            "service_url_deps".into(),
            JVal::Arr(service_url_deps.into_iter().map(JVal::Str).collect()),
        ),
        (
            "static_node_count".into(),
            JVal::IntNum(static_graph.nodes.len().to_string()),
        ),
        ("tls_on_ok".into(), JVal::Bool(tls_on_trace.ok)),
        (
            "tls_on_constraints".into(),
            JVal::Arr(
                tls_on_trace
                    .constraints
                    .iter()
                    .map(JVal::constraint_status)
                    .collect(),
            ),
        ),
        ("tls_on_inbound_db".into(), JVal::Arr(inbound_db)),
        ("tls_on_reverse_db_port".into(), JVal::Arr(rev_db_port)),
        ("tls_on_reverse_api_port".into(), JVal::Arr(rev_api_port)),
        ("tls_off_ok".into(), JVal::Bool(tls_off_trace.ok)),
        ("tls_off_skipped_constraint".into(), skipped),
    ])
}

// ---------------- Corpus Case 9: moltar_modes ----------------

fn build_moltar_fixture(open: bool) -> CompiledSchema {
    let schema = Type::object(
        IndexMap::from([
            ("number".into(), Type::number(NumberOptions::default())),
            ("negNumber".into(), Type::number(NumberOptions::default())),
            ("maxNumber".into(), Type::number(NumberOptions::default())),
            ("string".into(), Type::string(StringOptions::default())),
            ("longString".into(), Type::string(StringOptions::default())),
            ("boolean".into(), Type::boolean(BaseOptions::default())),
            (
                "deeplyNested".into(),
                Type::object(
                    IndexMap::from([
                        ("foo".into(), Type::string(StringOptions::default())),
                        ("num".into(), Type::number(NumberOptions::default())),
                        ("bool".into(), Type::boolean(BaseOptions::default())),
                    ]),
                    ObjectOptions {
                        name: Some("DeeplyNested".into()),
                        additional_properties: open,
                        ..Default::default()
                    },
                ),
            ),
        ]),
        ObjectOptions {
            name: Some("Fixture".into()),
            additional_properties: open,
            ..Default::default()
        },
    );
    TypeCompiler::compile(&schema, None).unwrap()
}

fn capture_assert_issues(res: Result<(), SchemaError>) -> Vec<JVal> {
    match res {
        Ok(()) => Vec::new(),
        Err(err) => err.issues.iter().map(JVal::issue).collect(),
    }
}

fn cv_get_prop<'a>(cv: &'a CoreValue, key: &str) -> Option<&'a CoreValue> {
    match cv {
        CoreValue::Object(entries) => entries.iter().rfind(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

fn run_moltar_modes(name: &str) -> JVal {
    let loose = build_moltar_fixture(true);
    let strict = build_moltar_fixture(false);

    let valid_exact = CoreValue::Object(vec![
        ("number".into(), CoreValue::Float(1.25)),
        ("negNumber".into(), CoreValue::Float(-3.5)),
        ("maxNumber".into(), CoreValue::Float(99.75)),
        ("string".into(), CoreValue::Str("alpha".into())),
        ("longString".into(), CoreValue::Str("omega-long".into())),
        ("boolean".into(), CoreValue::Bool(true)),
        (
            "deeplyNested".into(),
            CoreValue::Object(vec![
                ("foo".into(), CoreValue::Str("bar".into())),
                ("num".into(), CoreValue::Float(0.5)),
                ("bool".into(), CoreValue::Bool(false)),
            ]),
        ),
    ]);
    let valid_extra = CoreValue::Object(vec![
        ("number".into(), CoreValue::Float(1.25)),
        ("negNumber".into(), CoreValue::Float(-3.5)),
        ("maxNumber".into(), CoreValue::Float(99.75)),
        ("string".into(), CoreValue::Str("alpha".into())),
        ("longString".into(), CoreValue::Str("omega-long".into())),
        ("boolean".into(), CoreValue::Bool(true)),
        (
            "deeplyNested".into(),
            CoreValue::Object(vec![
                ("foo".into(), CoreValue::Str("bar".into())),
                ("num".into(), CoreValue::Float(0.5)),
                ("bool".into(), CoreValue::Bool(false)),
                ("extraNested".into(), CoreValue::Int(BigInt::from(42))),
            ]),
        ),
        ("extraRoot".into(), CoreValue::Str("keep".into())),
    ]);
    let invalid_wrong_type = CoreValue::Object(vec![
        ("number".into(), CoreValue::Float(1.25)),
        ("negNumber".into(), CoreValue::Float(-3.5)),
        ("maxNumber".into(), CoreValue::Float(99.75)),
        ("string".into(), CoreValue::Str("alpha".into())),
        ("longString".into(), CoreValue::Str("omega-long".into())),
        ("boolean".into(), CoreValue::Bool(true)),
        (
            "deeplyNested".into(),
            CoreValue::Object(vec![
                ("foo".into(), CoreValue::Str("bar".into())),
                ("num".into(), CoreValue::Str("not-a-number".into())),
                ("bool".into(), CoreValue::Bool(false)),
            ]),
        ),
    ]);
    let invalid_missing_nested = CoreValue::Object(vec![
        ("number".into(), CoreValue::Float(1.25)),
        ("negNumber".into(), CoreValue::Float(-3.5)),
        ("maxNumber".into(), CoreValue::Float(99.75)),
        ("string".into(), CoreValue::Str("alpha".into())),
        ("longString".into(), CoreValue::Str("omega-long".into())),
        ("boolean".into(), CoreValue::Bool(true)),
        (
            "deeplyNested".into(),
            CoreValue::Object(vec![
                ("foo".into(), CoreValue::Str("bar".into())),
                ("num".into(), CoreValue::Float(0.5)),
            ]),
        ),
    ]);

    let loose_extra_res = loose.safe_parse(valid_extra.clone(), None);
    let loose_extra_root = loose_extra_res
        .value
        .as_ref()
        .and_then(|v| cv_get_prop(v, "extraRoot"))
        .map(JVal::from_core)
        .unwrap_or(JVal::Null);
    let loose_extra_nested = loose_extra_res
        .value
        .as_ref()
        .and_then(|v| cv_get_prop(v, "deeplyNested"))
        .and_then(|dn| cv_get_prop(dn, "extraNested"))
        .map(JVal::from_core)
        .unwrap_or(JVal::Null);

    let sg = build_service_graph_schema();
    let sg_valid = sg_root(
        vec![
            ("api", sg_service("api.local", 8443, Some(true), vec![])),
            ("db", sg_service("db.local", 5432, None, vec![])),
        ],
        vec![
            sg_link("$.services[\"api\"]", "$.services[\"db\"]"),
            sg_link("$.services[\"db\"]", "$.services[\"api\"]"),
        ],
    );
    let sg_warn = sg_root(
        vec![
            ("api", sg_service("api.local", 8080, None, vec![])),
            ("db", sg_service("db.local", 5432, None, vec![])),
        ],
        vec![sg_link("$.services[\"api\"]", "$.services[\"db\"]")],
    );
    let sg_err = sg_root(
        vec![("api", sg_service("api.local", 8080, None, vec![]))],
        vec![sg_link("$.services[\"api\"]", "$.services[\"missing\"]")],
    );
    let sg_fail_warn = sg.with_standard_options(StandardOptions { fail_on_warn: true });
    let core_opts = ParseOptions {
        engine_mode: Some(EngineMode::Core),
    };

    JVal::Obj(vec![
        ("name".into(), JVal::Str(name.into())),
        ("loose_is_pure".into(), JVal::Bool(loose.is_pure_structural)),
        (
            "strict_is_pure".into(),
            JVal::Bool(strict.is_pure_structural),
        ),
        (
            "loose_check_exact".into(),
            JVal::Bool(loose.check_ref(&valid_exact, None)),
        ),
        (
            "loose_check_extra".into(),
            JVal::Bool(loose.check_ref(&valid_extra, None)),
        ),
        (
            "loose_parse_extra_ok".into(),
            JVal::Bool(loose_extra_res.ok),
        ),
        ("loose_extra_root".into(), loose_extra_root),
        ("loose_extra_nested".into(), loose_extra_nested),
        (
            "loose_assert_extra_ok".into(),
            JVal::Bool(loose.assert_valid(valid_extra.clone(), None).is_ok()),
        ),
        (
            "strict_check_exact".into(),
            JVal::Bool(strict.check_ref(&valid_exact, None)),
        ),
        (
            "strict_check_extra".into(),
            JVal::Bool(strict.check_ref(&valid_extra, None)),
        ),
        (
            "strict_check_wrong_type".into(),
            JVal::Bool(strict.check_ref(&invalid_wrong_type, None)),
        ),
        (
            "strict_check_missing".into(),
            JVal::Bool(strict.check_ref(&invalid_missing_nested, None)),
        ),
        (
            "strict_assert_exact_ok".into(),
            JVal::Bool(strict.assert_valid(valid_exact.clone(), None).is_ok()),
        ),
        (
            "strict_assert_extra_issues".into(),
            JVal::Arr(capture_assert_issues(
                strict.assert_valid(valid_extra, None),
            )),
        ),
        (
            "strict_assert_wrong_type_issues".into(),
            JVal::Arr(capture_assert_issues(
                strict.assert_valid(invalid_wrong_type.clone(), None),
            )),
        ),
        (
            "strict_assert_missing_issues".into(),
            JVal::Arr(capture_assert_issues(
                strict.assert_valid(invalid_missing_nested, None),
            )),
        ),
        (
            "strict_core_check_exact".into(),
            JVal::Bool(strict.check_ref(&valid_exact, Some(&core_opts))),
        ),
        (
            "strict_core_check_wrong_type".into(),
            JVal::Bool(strict.check_ref(&invalid_wrong_type, Some(&core_opts))),
        ),
        (
            "sg_check_valid".into(),
            JVal::Bool(sg.check_ref(&sg_valid, None)),
        ),
        (
            "sg_check_warn_default".into(),
            JVal::Bool(sg.check_ref(&sg_warn, None)),
        ),
        (
            "sg_check_warn_fail".into(),
            JVal::Bool(sg_fail_warn.check_ref(&sg_warn, None)),
        ),
        (
            "sg_assert_warn_fail_issues".into(),
            JVal::Arr(capture_assert_issues(
                sg_fail_warn.assert_valid(sg_warn, None),
            )),
        ),
        (
            "sg_check_error".into(),
            JVal::Bool(sg.check_ref(&sg_err, None)),
        ),
    ])
}

/// Execute every case in `tests/schema/cases.json` from the repository root and
/// return the serialized JSON array matching `tests/schema/expected.json`.
pub fn run() -> String {
    std::env::set_current_dir(repo_root()).unwrap();
    let text_cases = std::fs::read_to_string("tests/schema/cases.json").unwrap();
    let Ok(Value::JArr(cases)) = read_json(&text_cases) else {
        panic!("tests/schema/cases.json must be a JSON array");
    };
    let answers: Vec<JVal> = cases
        .iter()
        .map(|case| {
            let op = v_str(v_get(case, "op").unwrap());
            let name = v_str(v_get(case, "name").unwrap());
            match op {
                "ir_convergence_service_graph" => {
                    let source = v_str(v_get(case, "source").unwrap());
                    run_ir_convergence_service_graph(name, source)
                }
                "ir_convergence_all_20_expr_kinds" => run_ir_convergence_all_20_expr_kinds(name),
                "auto_vs_core_structural_parity" => run_auto_vs_core_parity(name),
                "boundary_precision" => run_boundary_precision(name),
                "service_graph_validation" => run_service_graph_validation(name),
                "json_schema_interop" => run_json_schema_roundtrip_and_losses(name),
                "json_schema_foreign_import" => run_json_schema_foreign_import(name),
                "dependency_graphs" => run_dependency_graphs(name),
                "moltar_modes" => run_moltar_modes(name),
                other => panic!("unknown schema corpus op: {other} ({name})"),
            }
        })
        .collect();
    JVal::Arr(answers).to_pretty(0)
}

#[allow(dead_code)]
fn main() {
    println!("{}", run());
}
