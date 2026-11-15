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
}
