//! Stage 2 schema, symbolic expressions, Draft 2020-12 JSON Schema, and dependency-graph
//! conformance tests: corpus parity against `tests/schema/expected.json` plus Rust-specific
//! zero-parser isolation, `MaybeAbsent<T>`, 64-bit `E5008` bounds, `RefPath<T>`, warm
//! `CompiledModel` cache reuse, and optional `--features serde` integration.
mod common;
use common::*;
use decl_lang::core::*;
use indexmap::IndexMap;
use num_bigint::BigInt;

#[test]
fn schema_corpus_matches_expected() {
    let got_raw = schema_corpus::run();
    let want_raw =
        std::fs::read_to_string(schema_corpus::repo_root().join("tests/schema/expected.json"))
            .unwrap();
    let got = parse(&got_raw);
    let want = parse(&want_raw);
    let (Value::JArr(got), Value::JArr(want)) = (&got, &want) else {
        panic!("expected JSON arrays");
    };
    assert_eq!(got.len(), want.len(), "every case answered");
    let mut failures = vec![];
    for (g, w) in got.iter().zip(want.iter()) {
        let g_txt = json_of(g);
        let w_txt = json_of(w);
        if !json_eq(g, w) || g_txt != w_txt {
            failures.push(format!(
                "{}\n      expected {}\n      got      {}",
                text(get(w, "name").unwrap()),
                &w_txt[..w_txt.len().min(300)],
                &g_txt[..g_txt.len().min(300)],
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "schema corpus failures:\n  {}",
        failures.join("\n  ")
    );
}

#[test]
fn parser_free_isolation() {
    let root = schema_corpus::repo_root();
    for rel in [
        "decl-rs/src/core_model.rs",
        "decl-rs/src/schema.rs",
        "decl-rs/src/json_schema.rs",
    ] {
        let src = std::fs::read_to_string(root.join(rel)).unwrap();
        assert!(
            !src.contains("crate::parse") && !src.contains("tree_sitter"),
            "{rel} must not depend on parse.rs or tree_sitter"
        );
    }
}

#[test]
fn maybe_absent_and_i64_bounds_and_ref_path() {
    let node_schema = Type::object(
        IndexMap::from([("label".to_string(), Type::string(StringOptions::default()))]),
        ObjectOptions {
            name: Some("Node".into()),
            ..Default::default()
        },
    );
    let root_schema = Type::object(
        IndexMap::from([
            ("big".to_string(), Type::bigint(IntOptions::default())),
            (
                "nodes".to_string(),
                Type::map(
                    &Type::string(StringOptions::default()),
                    &node_schema,
                    BaseOptions::default(),
                ),
            ),
            (
                "ptr".to_string(),
                Type::ref_to(&node_schema, BaseOptions::default()),
            ),
            (
                "opt_nullable".to_string(),
                Type::optional(
                    &Type::nullable(&Type::string(StringOptions::default()), None),
                    BaseOptions::default(),
                ),
            ),
        ]),
        ObjectOptions {
            name: Some("HostChecks".into()),
            ..Default::default()
        },
    );
    let compiled = TypeCompiler::compile(&root_schema, None).expect("compile host check schema");

    // 1. i64 overflow maps to E5008 when decoding as i64 via FromCoreValue
    let huge_big: BigInt = "99999999999999999999999999999".parse().unwrap();
    let huge_cv = CoreValue::Int(huge_big.clone());
    assert_eq!(BigInt::from_core_value(&huge_cv).unwrap(), huge_big);
    let err = i64::from_core_value(&huge_cv).expect_err("i64 overflow must fail");
    assert_eq!(err.code.as_deref(), Some("E5008"));

    // 2. MaybeAbsent<Option<String>> preserves Absent vs Present(None) vs Present(Some(s))
    let base_nodes = CoreValue::Object(vec![(
        "n1".into(),
        CoreValue::Object(vec![("label".into(), CoreValue::Str("primary".into()))]),
    )]);
    let doc_absent = CoreValue::Object(vec![
        ("big".into(), CoreValue::Int(BigInt::from(42))),
        ("nodes".into(), base_nodes.clone()),
        ("ptr".into(), CoreValue::Str("$.nodes[\"n1\"]".into())),
    ]);
    let parsed_absent = compiled.parse(doc_absent, None).unwrap();
    let entries_absent = match &parsed_absent {
        CoreValue::Object(es) => es,
        _ => panic!("expected object"),
    };
    let field_absent = entries_absent
        .iter()
        .find(|(k, _)| k == "opt_nullable")
        .map(|(_, v)| v);
    let ma_absent = match field_absent {
        None => MaybeAbsent::Absent,
        Some(v) => MaybeAbsent::Present(Option::<String>::from_core_value(v).unwrap()),
    };
    assert_eq!(ma_absent, MaybeAbsent::Absent);

    let doc_null = CoreValue::Object(vec![
        ("big".into(), CoreValue::Int(BigInt::from(42))),
        ("nodes".into(), base_nodes.clone()),
        ("ptr".into(), CoreValue::Str("$.nodes[\"n1\"]".into())),
        ("opt_nullable".into(), CoreValue::Null),
    ]);
    let parsed_null = compiled.parse(doc_null, None).unwrap();
    let entries_null = match &parsed_null {
        CoreValue::Object(es) => es,
        _ => panic!("expected object"),
    };
    let ma_null = MaybeAbsent::Present(
        Option::<String>::from_core_value(
            entries_null
                .iter()
                .find(|(k, _)| k == "opt_nullable")
                .map(|(_, v)| v)
                .unwrap(),
        )
        .unwrap(),
    );
    assert_eq!(ma_null, MaybeAbsent::Present(None));

    // 3. RefPath<T> and resolve_ref<T>
    #[derive(Debug, PartialEq, Eq)]
    struct NodeHost {
        label: String,
    }
    impl FromCoreValue for NodeHost {
        fn from_core_value_at(val: &CoreValue, path: &[PathSeg]) -> Result<Self, SchemaIssue> {
            let CoreValue::Object(es) = val else {
                return Err(SchemaIssue {
                    code: Some("E4001".into()),
                    id: None,
                    severity: IrSeverity::Error,
                    message: "expected object".into(),
                    path: path.to_vec(),
                    decl_path: "$".into(),
                });
            };
            let label = es
                .iter()
                .find(|(k, _)| k == "label")
                .map(|(_, v)| String::from_core_value(v))
                .transpose()?
                .unwrap_or_default();
            Ok(Self { label })
        }
    }
    let ptr_path: RefPath<NodeHost> = entries_null
        .iter()
        .find(|(k, _)| k == "ptr")
        .map(|(_, v)| RefPath::<NodeHost>::from_core_value(v).unwrap())
        .unwrap();
    let target = resolve_ref::<NodeHost>(&parsed_null, ptr_path.as_str()).unwrap();
    assert_eq!(
        target,
        NodeHost {
            label: "primary".into()
        }
    );

    // 4. QuantityValue codec roundtrip
    let q = QuantityValue::new(25.0, "ms");
    let q_cv = q.clone().into_core_value();
    assert_eq!(QuantityValue::from_core_value(&q_cv).unwrap(), q);

    // 5. Warm CompiledModel cache reuse across multiple evaluations
    let p_a = compiled.model().programs_ptr_addr();
    let _ = compiled.safe_parse_json(
        r#"{"big":1,"nodes":{"n1":{"label":"a"}},"ptr":"$.nodes[\"n1\"]"}"#,
        Some(&ParseOptions {
            engine_mode: Some(EngineMode::Core),
        }),
    );
    let _ = compiled.safe_parse_json(
        r#"{"big":2,"nodes":{"n1":{"label":"b"}},"ptr":"$.nodes[\"n1\"]"}"#,
        Some(&ParseOptions {
            engine_mode: Some(EngineMode::Core),
        }),
    );
    let p_b = compiled.model().programs_ptr_addr();
    assert_eq!(p_a, p_b);
}

#[cfg(feature = "serde")]
#[test]
fn serde_json_integration_roundtrip() {
    let schema = Type::object(
        IndexMap::from([
            ("host".to_string(), Type::string(StringOptions::default())),
            (
                "port".to_string(),
                Type::integer(IntOptions {
                    minimum: Some(BigInt::from(1)),
                    maximum: Some(BigInt::from(65535)),
                    ..Default::default()
                }),
            ),
        ]),
        ObjectOptions {
            name: Some("Endpoint".into()),
            ..Default::default()
        },
    );
    let compiled = TypeCompiler::compile(&schema, None).unwrap();
    let v = serde_json::json!({"host": "localhost", "port": 8080});
    assert!(compiled.validate_serde(&v, None).is_empty());
    let parsed = compiled.parse_serde(&v, None).unwrap();
    assert_eq!(parsed, v);
    assert!(compiled.check_serde(&v, None));
    assert!(compiled.assert_serde(&v, None).is_ok());

    let bad_extra = serde_json::json!({"host": "localhost", "port": 8080, "extra": true});
    assert!(!compiled.check_serde(&bad_extra, None));
    let err = compiled.assert_serde(&bad_extra, None).unwrap_err();
    assert_eq!(err.issues[0].code.as_deref(), Some("E4003"));

    #[derive(serde::Deserialize, Debug, PartialEq)]
    struct EndpointCfg {
        host: String,
        port: u16,
    }
    let decoded: EndpointCfg = compiled.parse_serde_as(&v, None).unwrap();
    assert_eq!(
        decoded,
        EndpointCfg {
            host: "localhost".into(),
            port: 8080,
        }
    );

    let open_num = TypeCompiler::compile(
        &Type::object(
            IndexMap::from([("x".into(), Type::number(NumberOptions::default()))]),
            ObjectOptions {
                additional_properties: true,
                ..Default::default()
            },
        ),
        None,
    )
    .unwrap();
    let int_in_float = serde_json::json!({"x": 3, "keep": "yes"});
    assert!(open_num.check_serde(&int_in_float, None));
    let norm = open_num.parse_serde(&int_in_float, None).unwrap();
    assert_eq!(norm, serde_json::json!({"x": 3.0, "keep": "yes"}));
}

#[test]
fn check_ref_and_assert_valid_cover_unions_and_core() {
    let union_schema = Type::union(
        vec![
            Type::object(
                IndexMap::from([
                    ("kind".into(), Type::literal("http", BaseOptions::default())),
                    (
                        "port".into(),
                        Type::integer(IntOptions {
                            minimum: Some(BigInt::from(1)),
                            maximum: Some(BigInt::from(65535)),
                            ..Default::default()
                        }),
                    ),
                ]),
                ObjectOptions {
                    name: Some("Http".into()),
                    ..Default::default()
                },
            ),
            Type::object(
                IndexMap::from([
                    ("kind".into(), Type::literal("unix", BaseOptions::default())),
                    ("sock".into(), Type::string(StringOptions::default())),
                ]),
                ObjectOptions {
                    name: Some("Unix".into()),
                    ..Default::default()
                },
            ),
        ],
        BaseOptions::default(),
    );
    let compiled = TypeCompiler::compile(&union_schema, None).unwrap();
    assert!(compiled.is_pure_structural);
    let ok_val = CoreValue::Object(vec![
        ("kind".into(), CoreValue::Str("http".into())),
        ("port".into(), CoreValue::Int(BigInt::from(443))),
    ]);
    let bad_val = CoreValue::Object(vec![
        ("kind".into(), CoreValue::Str("http".into())),
        ("port".into(), CoreValue::Int(BigInt::from(0))),
    ]);
    assert!(compiled.check_ref(&ok_val, None));
    assert!(!compiled.check_ref(&bad_val, None));
    assert!(compiled.assert_valid(ok_val, None).is_ok());
    let err = compiled.assert_valid(bad_val, None).unwrap_err();
    assert_eq!(err.issues[0].code.as_deref(), Some("E4001"));

    let num_union = Type::union(
        vec![
            Type::object(
                IndexMap::from([
                    ("kind".into(), Type::literal("num", BaseOptions::default())),
                    ("weight".into(), Type::number(NumberOptions::default())),
                ]),
                ObjectOptions {
                    name: Some("NumArm".into()),
                    ..Default::default()
                },
            ),
            Type::object(
                IndexMap::from([
                    ("kind".into(), Type::literal("tag", BaseOptions::default())),
                    ("label".into(), Type::string(StringOptions::default())),
                ]),
                ObjectOptions {
                    name: Some("TagArm".into()),
                    ..Default::default()
                },
            ),
        ],
        BaseOptions::default(),
    );
    let compiled_num_union = TypeCompiler::compile(&num_union, None).unwrap();
    let int_in_float_arm = CoreValue::Object(vec![
        ("kind".into(), CoreValue::Str("num".into())),
        ("weight".into(), CoreValue::Int(BigInt::from(3))),
    ]);
    let core_opts = ParseOptions {
        engine_mode: Some(EngineMode::Core),
    };
    let parsed_core = compiled_num_union
        .safe_parse(int_in_float_arm.clone(), Some(&core_opts))
        .value
        .unwrap();
    assert_eq!(
        parsed_core,
        CoreValue::Object(vec![
            ("kind".into(), CoreValue::Str("num".into())),
            ("weight".into(), CoreValue::Float(3.0)),
        ])
    );
    assert!(compiled_num_union.check_ref(&int_in_float_arm, Some(&core_opts)));
}

fn build_rel_service_graph_for_test() -> CompiledSchema {
    let unused_diag = diagnostic(
        "unused_service",
        vec![DiagnosticParamSpec::new(
            "name",
            &Type::string(StringOptions::default()),
        )],
        IrSeverity::Warn,
        |p| {
            tpl([
                TemplateFragment::from("unused service "),
                TemplateFragment::from(p.field("name")),
            ])
        },
    );
    let unused_diag_call = unused_diag.clone();
    let link_ref = Type::ref_type("Link", None, BaseOptions::default());
    let link_ref_rule = link_ref.clone();
    let str_ty = Type::string(StringOptions::default());
    let service = Type::object_with(
        IndexMap::from([
            (
                "host".to_string(),
                Type::string(StringOptions {
                    pattern: Some("^[a-z0-9.-]+$".to_string()),
                    ..Default::default()
                }),
            ),
            (
                "port".to_string(),
                Type::integer(IntOptions {
                    minimum: Some(BigInt::from(1)),
                    maximum: Some(BigInt::from(65535)),
                    ..Default::default()
                }),
            ),
            (
                "tls".to_string(),
                Type::defaulted(
                    &Type::boolean(BaseOptions::default()),
                    false,
                    BaseOptions::default(),
                ),
            ),
        ]),
        move |s| ObjectRules {
            derived: IndexMap::from([(
                "url".to_string(),
                DerivedSpec::Typed(
                    str_ty.clone(),
                    tpl([
                        TemplateFragment::from("http://"),
                        TemplateFragment::from(s.field("host")),
                        TemplateFragment::from(":"),
                        TemplateFragment::from(s.field("port")),
                    ]),
                ),
            )]),
            asserts: vec![assert_rule(
                "has_inbound",
                std_fn::array::count(ctx::referrers(&link_ref_rule, "to")).gt(0i64),
                Some(unused_diag_call.call(vec![ctx::key()])),
            )],
            when: vec![when_rule(
                s.field("tls"),
                [assert_rule(
                    "tls_port",
                    s.field("port").ne(80i64),
                    Some(AssertTail::message("tls service must not use port 80")),
                )],
            )],
            ..Default::default()
        },
        ObjectOptions {
            name: Some("Service".to_string()),
            ..Default::default()
        },
    );
    let link = Type::object_with(
        IndexMap::from([
            (
                "from".to_string(),
                Type::ref_to(&service, BaseOptions::default()),
            ),
            (
                "to".to_string(),
                Type::ref_to(&service, BaseOptions::default()),
            ),
            (
                "weight".to_string(),
                Type::defaulted(
                    &Type::integer(IntOptions {
                        minimum: Some(BigInt::from(1)),
                        maximum: Some(BigInt::from(100)),
                        ..Default::default()
                    }),
                    1i64,
                    BaseOptions::default(),
                ),
            ),
        ]),
        |l| ObjectRules {
            asserts: vec![assert_rule(
                "no_self_loop",
                l.field("from").ne(l.field("to")),
                Some(AssertTail::message("self-loop disallowed")),
            )],
            ..Default::default()
        },
        ObjectOptions {
            name: Some("Link".to_string()),
            ..Default::default()
        },
    );
    let topology = Type::object(
        IndexMap::from([
            (
                "services".to_string(),
                Type::map(
                    &Type::string(StringOptions::default()),
                    &service,
                    BaseOptions::default(),
                ),
            ),
            (
                "links".to_string(),
                Type::array(&link, ArrayOptions::default()),
            ),
        ]),
        ObjectOptions {
            name: Some("Topology".to_string()),
            ..Default::default()
        },
    );
    let spec = SchemaCompileInput {
        diagnostics: vec![unused_diag],
        ..SchemaCompileInput::from_root(&topology)
    };
    TypeCompiler::compile_spec(&spec, None).unwrap()
}

fn issue_sigs(issues: &[SchemaIssue]) -> Vec<(Option<String>, IrSeverity, String)> {
    issues
        .iter()
        .map(|i| (i.code.clone(), i.severity, i.decl_path.clone()))
        .collect()
}

#[test]
fn relational_and_fastplan_edge_cases() {
    let compiled = build_rel_service_graph_for_test();
    assert!(!compiled.is_pure_structural);
    let core_opts = ParseOptions {
        engine_mode: Some(EngineMode::Core),
    };

    let valid_doc = CoreValue::Object(vec![
        (
            "services".into(),
            CoreValue::Object(vec![
                (
                    "a".into(),
                    CoreValue::Object(vec![
                        ("host".into(), CoreValue::Str("api.local".into())),
                        ("port".into(), CoreValue::Int(BigInt::from(8080))),
                    ]),
                ),
                (
                    "b".into(),
                    CoreValue::Object(vec![
                        ("host".into(), CoreValue::Str("db.local".into())),
                        ("port".into(), CoreValue::Int(BigInt::from(5432))),
                        ("tls".into(), CoreValue::Bool(true)),
                    ]),
                ),
            ]),
        ),
        (
            "links".into(),
            CoreValue::Array(vec![
                CoreValue::Object(vec![
                    ("from".into(), CoreValue::Str("$.services[\"a\"]".into())),
                    ("to".into(), CoreValue::Str("$.services[\"b\"]".into())),
                ]),
                CoreValue::Object(vec![
                    ("from".into(), CoreValue::Str("$.services[\"b\"]".into())),
                    ("to".into(), CoreValue::Str("$.services[\"a\"]".into())),
                ]),
            ]),
        ),
    ]);

    let auto_res = compiled.safe_parse(valid_doc.clone(), None);
    let core_res = compiled.safe_parse(valid_doc.clone(), Some(&core_opts));
    assert!(auto_res.ok && core_res.ok);
    assert!(auto_res.issues.is_empty() && auto_res.warnings.is_empty());
    assert_eq!(auto_res.value, core_res.value);
    assert!(compiled.check_ref(&valid_doc, None));
    assert!(compiled.check_ref(&valid_doc, Some(&core_opts)));
    assert!(compiled.assert_valid(valid_doc.clone(), None).is_ok());
    assert!(compiled.assert_valid(valid_doc, Some(&core_opts)).is_ok());

    let valid_json = r#"{"services":{"a":{"host":"api.local","port":8080},"b":{"host":"db.local","port":5432,"tls":true}},"links":[{"from":"$.services[\"a\"]","to":"$.services[\"b\"]"},{"from":"$.services[\"b\"]","to":"$.services[\"a\"]"}]}"#;
    let json_auto = compiled.safe_parse_json(valid_json, None);
    let json_core = compiled.safe_parse_json(valid_json, Some(&core_opts));
    assert!(json_auto.ok && json_core.ok);
    assert_eq!(json_auto.value, core_res.value);
    assert_eq!(json_core.value, core_res.value);

    // W6001 warning + fail_on_warn
    let warn_doc = CoreValue::Object(vec![
        (
            "services".into(),
            CoreValue::Object(vec![
                (
                    "a".into(),
                    CoreValue::Object(vec![
                        ("host".into(), CoreValue::Str("api.local".into())),
                        ("port".into(), CoreValue::Int(BigInt::from(8080))),
                    ]),
                ),
                (
                    "b".into(),
                    CoreValue::Object(vec![
                        ("host".into(), CoreValue::Str("db.local".into())),
                        ("port".into(), CoreValue::Int(BigInt::from(5432))),
                    ]),
                ),
            ]),
        ),
        (
            "links".into(),
            CoreValue::Array(vec![CoreValue::Object(vec![
                ("from".into(), CoreValue::Str("$.services[\"a\"]".into())),
                ("to".into(), CoreValue::Str("$.services[\"b\"]".into())),
            ])]),
        ),
    ]);
    let warn_auto = compiled.safe_parse(warn_doc.clone(), None);
    let warn_core = compiled.safe_parse(warn_doc.clone(), Some(&core_opts));
    assert!(warn_auto.ok && warn_core.ok);
    assert_eq!(warn_auto.warnings.len(), 1);
    assert_eq!(warn_auto.warnings[0].code.as_deref(), Some("W6001"));
    assert_eq!(
        warn_auto.warnings[0].id.as_deref(),
        Some("Service.has_inbound")
    );
    assert_eq!(
        issue_sigs(&warn_auto.warnings),
        issue_sigs(&warn_core.warnings)
    );

    let strict_warn = compiled.with_standard_options(StandardOptions { fail_on_warn: true });
    assert!(!strict_warn.check_ref(&warn_doc, None));
    assert!(!strict_warn.check_ref(&warn_doc, Some(&core_opts)));
    assert!(strict_warn.assert_valid(warn_doc.clone(), None).is_err());
    assert!(strict_warn
        .assert_valid(warn_doc, Some(&core_opts))
        .is_err());

    // E6002 dangling & non-canonical refs
    let bad_ref_doc = CoreValue::Object(vec![
        (
            "services".into(),
            CoreValue::Object(vec![
                (
                    "a".into(),
                    CoreValue::Object(vec![
                        ("host".into(), CoreValue::Str("api.local".into())),
                        ("port".into(), CoreValue::Int(BigInt::from(8080))),
                    ]),
                ),
                (
                    "b".into(),
                    CoreValue::Object(vec![
                        ("host".into(), CoreValue::Str("db.local".into())),
                        ("port".into(), CoreValue::Int(BigInt::from(5432))),
                    ]),
                ),
            ]),
        ),
        (
            "links".into(),
            CoreValue::Array(vec![
                CoreValue::Object(vec![
                    (
                        "from".into(),
                        CoreValue::Str("$.services[\"ghost\"]".into()),
                    ),
                    ("to".into(), CoreValue::Str("$.services[\"b\"]".into())),
                ]),
                CoreValue::Object(vec![
                    (
                        "from".into(),
                        CoreValue::Str("$[\"services\"][\"a\"]".into()),
                    ),
                    ("to".into(), CoreValue::Str("$.services[\"a\"]".into())),
                ]),
            ]),
        ),
    ]);
    let bad_ref_auto = compiled.safe_parse(bad_ref_doc.clone(), None);
    let bad_ref_core = compiled.safe_parse(bad_ref_doc, Some(&core_opts));
    assert!(!bad_ref_auto.ok && !bad_ref_core.ok);
    assert!(bad_ref_auto
        .issues
        .iter()
        .any(|e| e.code.as_deref() == Some("E6002")));
    assert_eq!(
        issue_sigs(&bad_ref_auto.issues),
        issue_sigs(&bad_ref_core.issues)
    );

    // E4001 wrong ref target type
    let wrong_tgt_doc = CoreValue::Object(vec![
        (
            "services".into(),
            CoreValue::Object(vec![
                (
                    "a".into(),
                    CoreValue::Object(vec![
                        ("host".into(), CoreValue::Str("api.local".into())),
                        ("port".into(), CoreValue::Int(BigInt::from(8080))),
                    ]),
                ),
                (
                    "b".into(),
                    CoreValue::Object(vec![
                        ("host".into(), CoreValue::Str("db.local".into())),
                        ("port".into(), CoreValue::Int(BigInt::from(5432))),
                    ]),
                ),
            ]),
        ),
        (
            "links".into(),
            CoreValue::Array(vec![
                CoreValue::Object(vec![
                    ("from".into(), CoreValue::Str("$.services[\"a\"]".into())),
                    ("to".into(), CoreValue::Str("$.links[0]".into())),
                ]),
                CoreValue::Object(vec![
                    ("from".into(), CoreValue::Str("$.services[\"b\"]".into())),
                    ("to".into(), CoreValue::Str("$.services[\"a\"]".into())),
                ]),
            ]),
        ),
    ]);
    let wrong_tgt_auto = compiled.safe_parse(wrong_tgt_doc.clone(), None);
    let wrong_tgt_core = compiled.safe_parse(wrong_tgt_doc, Some(&core_opts));
    assert!(!wrong_tgt_auto.ok && !wrong_tgt_core.ok);
    assert!(wrong_tgt_auto
        .issues
        .iter()
        .any(|e| e.code.as_deref() == Some("E4001")));
    assert_eq!(
        issue_sigs(&wrong_tgt_auto.issues),
        issue_sigs(&wrong_tgt_core.issues)
    );

    // E6001 no_self_loop and When tls_port
    let assert_when_doc = CoreValue::Object(vec![
        (
            "services".into(),
            CoreValue::Object(vec![(
                "a".into(),
                CoreValue::Object(vec![
                    ("host".into(), CoreValue::Str("api.local".into())),
                    ("port".into(), CoreValue::Int(BigInt::from(80))),
                    ("tls".into(), CoreValue::Bool(true)),
                ]),
            )]),
        ),
        (
            "links".into(),
            CoreValue::Array(vec![CoreValue::Object(vec![
                ("from".into(), CoreValue::Str("$.services[\"a\"]".into())),
                ("to".into(), CoreValue::Str("$.services[\"a\"]".into())),
            ])]),
        ),
    ]);
    let aw_auto = compiled.safe_parse(assert_when_doc.clone(), None);
    let aw_core = compiled.safe_parse(assert_when_doc, Some(&core_opts));
    assert!(!aw_auto.ok && !aw_core.ok);
    assert_eq!(
        aw_auto
            .issues
            .iter()
            .filter(|e| e.code.as_deref() == Some("E6001"))
            .count(),
        2
    );
    assert_eq!(issue_sigs(&aw_auto.issues), issue_sigs(&aw_core.issues));

    // E4005 supplied derived url
    let derived_sup_doc = CoreValue::Object(vec![
        (
            "services".into(),
            CoreValue::Object(vec![(
                "a".into(),
                CoreValue::Object(vec![
                    ("host".into(), CoreValue::Str("api.local".into())),
                    ("port".into(), CoreValue::Int(BigInt::from(8080))),
                    ("url".into(), CoreValue::Str("http://supplied:1".into())),
                ]),
            )]),
        ),
        ("links".into(), CoreValue::Array(Vec::new())),
    ]);
    let ds_auto = compiled.safe_parse(derived_sup_doc.clone(), None);
    let ds_core = compiled.safe_parse(derived_sup_doc, Some(&core_opts));
    assert!(!ds_auto.ok && !ds_core.ok);
    assert!(ds_auto
        .issues
        .iter()
        .any(|e| e.code.as_deref() == Some("E4005")));
    assert_eq!(issue_sigs(&ds_auto.issues), issue_sigs(&ds_core.issues));

    // Structural FastPlan: -0.0 -> +0.0, open record extras, closed nested E4003
    let nz_schema = TypeCompiler::compile(
        &Type::object(
            IndexMap::from([
                ("num".to_string(), Type::number(NumberOptions::default())),
                (
                    "lit".to_string(),
                    Type::literal(0.0f64, BaseOptions::default()),
                ),
                (
                    "rng".to_string(),
                    Type::number(NumberOptions {
                        minimum: Some(-1.0),
                        maximum: Some(1.0),
                        ..Default::default()
                    }),
                ),
            ]),
            ObjectOptions::default(),
        ),
        None,
    )
    .unwrap();
    let nz_in = CoreValue::Object(vec![
        ("num".into(), CoreValue::Float(-0.0)),
        ("lit".into(), CoreValue::Float(-0.0)),
        ("rng".into(), CoreValue::Float(-0.0)),
    ]);
    let nz_auto = nz_schema.safe_parse(nz_in.clone(), None);
    let nz_core = nz_schema.safe_parse(nz_in, Some(&core_opts));
    assert!(nz_auto.ok && nz_core.ok);
    assert_eq!(nz_auto.value, nz_core.value);
    if let Some(CoreValue::Object(entries)) = nz_auto.value {
        for (_, v) in entries {
            if let CoreValue::Float(f) = v {
                assert!(f == 0.0 && f.is_sign_positive());
            } else {
                panic!("expected float");
            }
        }
    }

    let open_schema = TypeCompiler::compile(
        &Type::object(
            IndexMap::from([("req".to_string(), Type::string(StringOptions::default()))]),
            ObjectOptions {
                additional_properties: true,
                ..Default::default()
            },
        ),
        None,
    )
    .unwrap();
    let open_in = CoreValue::Object(vec![
        ("req".into(), CoreValue::Str("ok".into())),
        ("extra".into(), CoreValue::Int(BigInt::from(42))),
    ]);
    let open_auto = open_schema.safe_parse(open_in.clone(), None);
    let open_core = open_schema.safe_parse(open_in, Some(&core_opts));
    assert!(open_auto.ok && open_core.ok);
    assert_eq!(open_auto.value, open_core.value);

    let closed_nested = TypeCompiler::compile(
        &Type::object(
            IndexMap::from([
                ("a".to_string(), Type::integer(IntOptions::default())),
                (
                    "nested".to_string(),
                    Type::object(
                        IndexMap::from([(
                            "ok".to_string(),
                            Type::string(StringOptions::default()),
                        )]),
                        ObjectOptions::default(),
                    ),
                ),
            ]),
            ObjectOptions::default(),
        ),
        None,
    )
    .unwrap();
    let closed_in = CoreValue::Object(vec![
        ("a".into(), CoreValue::Int(BigInt::from(1))),
        (
            "nested".into(),
            CoreValue::Object(vec![
                ("ok".into(), CoreValue::Str("yes".into())),
                ("extraInner".into(), CoreValue::Int(BigInt::from(1))),
            ]),
        ),
        ("extraTop".into(), CoreValue::Bool(true)),
    ]);
    let closed_auto = closed_nested.safe_parse(closed_in.clone(), None);
    let closed_core = closed_nested.safe_parse(closed_in, Some(&core_opts));
    assert!(!closed_auto.ok && !closed_core.ok);
    assert_eq!(
        closed_auto
            .issues
            .iter()
            .filter(|e| e.code.as_deref() == Some("E4003"))
            .count(),
        2
    );
    assert_eq!(
        issue_sigs(&closed_auto.issues),
        issue_sigs(&closed_core.issues)
    );
}

#[cfg(feature = "serde")]
#[test]
fn serde_relational_and_invalid_fastplan_parity() {
    let compiled = build_rel_service_graph_for_test();
    let core_opts = ParseOptions {
        engine_mode: Some(EngineMode::Core),
    };

    let valid_json = serde_json::json!({
        "services": {
            "a": {"host": "api.local", "port": 8080},
            "b": {"host": "db.local", "port": 5432, "tls": true}
        },
        "links": [
            {"from": "$.services[\"a\"]", "to": "$.services[\"b\"]"},
            {"from": "$.services[\"b\"]", "to": "$.services[\"a\"]"}
        ]
    });
    let s_auto = compiled.safe_parse_serde(&valid_json, None);
    let s_core = compiled.safe_parse_serde(&valid_json, Some(&core_opts));
    assert!(s_auto.ok && s_core.ok);
    assert_eq!(s_auto.value, s_core.value);
    assert!(compiled.validate_serde(&valid_json, None).is_empty());
    assert!(compiled.check_serde(&valid_json, None));
    assert!(compiled.assert_serde(&valid_json, None).is_ok());
    assert_eq!(
        compiled.parse_serde(&valid_json, None).unwrap(),
        s_core.value.unwrap()
    );

    let warn_json = serde_json::json!({
        "services": {
            "a": {"host": "api.local", "port": 8080},
            "b": {"host": "db.local", "port": 5432}
        },
        "links": [{"from": "$.services[\"a\"]", "to": "$.services[\"b\"]"}]
    });
    let sw_auto = compiled.safe_parse_serde(&warn_json, None);
    let sw_core = compiled.safe_parse_serde(&warn_json, Some(&core_opts));
    assert!(sw_auto.ok && sw_core.ok);
    assert_eq!(issue_sigs(&sw_auto.warnings), issue_sigs(&sw_core.warnings));
    let strict_warn = compiled.with_standard_options(StandardOptions { fail_on_warn: true });
    assert!(!strict_warn.check_serde(&warn_json, None));
    assert!(strict_warn.assert_serde(&warn_json, None).is_err());

    for bad_json in [
        serde_json::json!({
            "services": {"a": {"host": "api.local", "port": 8080}, "b": {"host": "db.local", "port": 5432}},
            "links": [
                {"from": "$.services[\"ghost\"]", "to": "$.services[\"b\"]"},
                {"from": "$[\"services\"][\"a\"]", "to": "$.services[\"a\"]"}
            ]
        }),
        serde_json::json!({
            "services": {"a": {"host": "api.local", "port": 8080}, "b": {"host": "db.local", "port": 5432}},
            "links": [
                {"from": "$.services[\"a\"]", "to": "$.links[0]"},
                {"from": "$.services[\"b\"]", "to": "$.services[\"a\"]"}
            ]
        }),
        serde_json::json!({
            "services": {"a": {"host": "api.local", "port": 80, "tls": true}},
            "links": [{"from": "$.services[\"a\"]", "to": "$.services[\"a\"]"}]
        }),
        serde_json::json!({
            "services": {"a": {"host": "api.local", "port": 8080, "url": "http://supplied:1"}},
            "links": []
        }),
    ] {
        let ra = compiled.safe_parse_serde(&bad_json, None);
        let rc = compiled.safe_parse_serde(&bad_json, Some(&core_opts));
        assert!(!ra.ok && !rc.ok);
        assert_eq!(issue_sigs(&ra.issues), issue_sigs(&rc.issues));
        assert_eq!(
            issue_sigs(&compiled.validate_serde(&bad_json, None)),
            issue_sigs(&rc.issues)
        );
        assert!(!compiled.check_serde(&bad_json, None));
        assert!(compiled.assert_serde(&bad_json, None).is_err());
    }

    // Invalid nested union and E4003 parity between safe_parse_serde/validate_serde/assert_serde and CoreValue
    let nested_union_schema = TypeCompiler::compile(
        &Type::object(
            IndexMap::from([(
                "deeplyNested".to_string(),
                Type::object(
                    IndexMap::from([
                        ("num".to_string(), Type::number(NumberOptions::default())),
                        (
                            "endpoint".to_string(),
                            Type::union(
                                vec![
                                    Type::object(
                                        IndexMap::from([
                                            (
                                                "kind".into(),
                                                Type::literal("http", BaseOptions::default()),
                                            ),
                                            (
                                                "port".into(),
                                                Type::integer(IntOptions {
                                                    minimum: Some(BigInt::from(1)),
                                                    maximum: Some(BigInt::from(65535)),
                                                    ..Default::default()
                                                }),
                                            ),
                                        ]),
                                        ObjectOptions::default(),
                                    ),
                                    Type::object(
                                        IndexMap::from([
                                            (
                                                "kind".into(),
                                                Type::literal("grpc", BaseOptions::default()),
                                            ),
                                            (
                                                "socket".into(),
                                                Type::string(StringOptions::default()),
                                            ),
                                        ]),
                                        ObjectOptions::default(),
                                    ),
                                ],
                                BaseOptions::default(),
                            ),
                        ),
                    ]),
                    ObjectOptions::default(),
                ),
            )]),
            ObjectOptions::default(),
        ),
        None,
    )
    .unwrap();
    let bad_nested = serde_json::json!({
        "deeplyNested": {
            "num": "not-a-number",
            "endpoint": {"kind": "http", "port": "bad-port", "extraEp": 1},
            "extraInner": true
        },
        "extraTop": 42
    });
    let serde_out = nested_union_schema.safe_parse_serde(&bad_nested, None);
    let core_out = nested_union_schema.safe_parse(
        decl_lang::core::serde_value_to_core_value(&bad_nested),
        Some(&core_opts),
    );
    assert!(!serde_out.ok && !core_out.ok);
    assert_eq!(issue_sigs(&serde_out.issues), issue_sigs(&core_out.issues));
    assert_eq!(
        issue_sigs(&nested_union_schema.validate_serde(&bad_nested, None)),
        issue_sigs(&core_out.issues)
    );
    let assert_err = nested_union_schema
        .assert_serde(&bad_nested, None)
        .unwrap_err();
    assert_eq!(issue_sigs(&assert_err.issues), issue_sigs(&core_out.issues));
}
