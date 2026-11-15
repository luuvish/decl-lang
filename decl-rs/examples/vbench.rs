//! Same Stage 2 validator benchmark workloads as the TypeScript and Python drivers.

use decl_lang::core::{
    assert_rule, diagnostic, std_fn, tpl, when_rule, ArrayOptions, AssertTail, BaseOptions,
    CompiledSchema, CoreValue, DerivedSpec, DiagnosticParamSpec, EngineMode, IntOptions,
    IrSeverity, NumberOptions, ObjectOptions, ObjectRules, ParseOptions, SchemaCompileInput,
    SchemaExpr, SchemaType, StringOptions, TemplateFragment, Type, TypeCompiler,
};
use decl_lang::semantics::{read_json, Value};
use indexmap::IndexMap;
use num_bigint::BigInt;
use std::time::Instant;

#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn json_get<'a>(v: &'a Value, key: &str) -> &'a Value {
    let Value::JObj(es) = v else {
        panic!("object expected");
    };
    &es.iter().find(|(k, _)| k == key).unwrap().1
}

fn json_usize(v: &Value) -> usize {
    let Value::Int(n) = v else {
        panic!("integer expected");
    };
    n.to_string().parse().unwrap()
}

fn props_map<const N: usize>(items: [(&str, SchemaType); N]) -> IndexMap<String, SchemaType> {
    items.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn derived_map<const N: usize>(
    items: [(&str, (&SchemaType, SchemaExpr)); N],
) -> IndexMap<String, DerivedSpec> {
    items
        .into_iter()
        .map(|(k, (t, e))| (k.to_string(), DerivedSpec::Typed(t.clone(), e)))
        .collect()
}

fn build_moltar_schema(open: bool) -> CompiledSchema {
    let endpoint = Type::union(
        vec![
            Type::object(
                props_map([
                    ("kind", Type::literal("http", BaseOptions::default())),
                    (
                        "port",
                        Type::integer(IntOptions {
                            minimum: Some(BigInt::from(1)),
                            maximum: Some(BigInt::from(65535)),
                            ..Default::default()
                        }),
                    ),
                ]),
                ObjectOptions {
                    name: Some(if open { "HttpOpen" } else { "HttpStrict" }.into()),
                    additional_properties: open,
                    ..Default::default()
                },
            ),
            Type::object(
                props_map([
                    ("kind", Type::literal("grpc", BaseOptions::default())),
                    (
                        "socket",
                        Type::string(StringOptions {
                            pattern: Some("^[a-z0-9_./-]+$".into()),
                            ..Default::default()
                        }),
                    ),
                ]),
                ObjectOptions {
                    name: Some(if open { "GrpcOpen" } else { "GrpcStrict" }.into()),
                    additional_properties: open,
                    ..Default::default()
                },
            ),
        ],
        BaseOptions::default(),
    );

    let deeply_nested = Type::object(
        props_map([
            ("foo", Type::string(StringOptions::default())),
            ("num", Type::number(NumberOptions::default())),
            ("bool", Type::boolean(BaseOptions::default())),
            (
                "tags",
                Type::array(
                    &Type::string(StringOptions::default()),
                    ArrayOptions {
                        min_items: Some(1),
                        ..Default::default()
                    },
                ),
            ),
            ("endpoint", endpoint),
        ]),
        ObjectOptions {
            name: Some(if open { "DeepOpen" } else { "DeepStrict" }.into()),
            additional_properties: open,
            ..Default::default()
        },
    );

    let fixture = Type::object(
        props_map([
            ("number", Type::number(NumberOptions::default())),
            ("negNumber", Type::number(NumberOptions::default())),
            ("maxNumber", Type::number(NumberOptions::default())),
            ("string", Type::string(StringOptions::default())),
            ("longString", Type::string(StringOptions::default())),
            ("boolean", Type::boolean(BaseOptions::default())),
            ("deeplyNested", deeply_nested),
        ]),
        ObjectOptions {
            name: Some(if open { "FixtureOpen" } else { "FixtureStrict" }.into()),
            additional_properties: open,
            ..Default::default()
        },
    );
    TypeCompiler::compile(&fixture, None).unwrap()
}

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
            ObjectRules {
                derived: derived_map([(
                    "url",
                    (&t_str, s.field("tls").if_then_else(https_tpl, http_tpl)),
                )]),
                asserts: vec![assert_rule(
                    "referenced",
                    std_fn::array::count(decl_lang::core::ctx::referrers(
                        link_ref_rule.clone(),
                        "target",
                    ))
                    .ge(1),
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
                ..Default::default()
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
    TypeCompiler::compile_spec(&spec, None).unwrap()
}

fn make_moltar_items(count: usize, extra: bool, bad: bool) -> Vec<CoreValue> {
    let mut items = Vec::with_capacity(count);
    for i in 0..count {
        let endpoint = if i % 2 == 0 {
            CoreValue::Object(vec![
                ("kind".into(), CoreValue::Str("http".into())),
                (
                    "port".into(),
                    CoreValue::Int(BigInt::from(8000 + (i % 1000))),
                ),
            ])
        } else {
            CoreValue::Object(vec![
                ("kind".into(), CoreValue::Str("grpc".into())),
                (
                    "socket".into(),
                    CoreValue::Str(format!("unix/svc-{i}.sock")),
                ),
            ])
        };
        let mut deep = vec![
            ("foo".into(), CoreValue::Str(format!("bar-{i}"))),
            (
                "num".into(),
                if bad {
                    CoreValue::Str(format!("bad-{i}"))
                } else {
                    CoreValue::Float(0.5 + (i % 5) as f64 * 0.25)
                },
            ),
            ("bool".into(), CoreValue::Bool(i % 2 == 0)),
            (
                "tags".into(),
                CoreValue::Array(vec![
                    CoreValue::Str("prod".into()),
                    CoreValue::Str(format!("tier-{}", i % 4)),
                ]),
            ),
            ("endpoint".into(), endpoint),
        ];
        if extra {
            deep.push(("extraNested".into(), CoreValue::Int(BigInt::from(i + 1))));
        }
        let mut obj = vec![
            (
                "number".into(),
                CoreValue::Float(1.25 + (i % 7) as f64 * 0.25),
            ),
            (
                "negNumber".into(),
                CoreValue::Float(-3.5 - (i % 3) as f64 * 0.5),
            ),
            ("maxNumber".into(), CoreValue::Float(99.75)),
            ("string".into(), CoreValue::Str(format!("alpha-{i}"))),
            (
                "longString".into(),
                CoreValue::Str("omega-long-payload-value".into()),
            ),
            ("boolean".into(), CoreValue::Bool(i % 3 != 0)),
            ("deeplyNested".into(), CoreValue::Object(deep)),
        ];
        if extra {
            obj.push(("extraRoot".into(), CoreValue::Str(format!("keep-{i}"))));
        }
        items.push(CoreValue::Object(obj));
    }
    items
}

#[cfg(feature = "serde")]
fn make_moltar_serde_items(count: usize, extra: bool, bad: bool) -> Vec<serde_json::Value> {
    let mut items = Vec::with_capacity(count);
    for i in 0..count {
        let endpoint = if i % 2 == 0 {
            serde_json::json!({ "kind": "http", "port": 8000 + (i % 1000) })
        } else {
            serde_json::json!({ "kind": "grpc", "socket": format!("unix/svc-{i}.sock") })
        };
        let mut deep = serde_json::Map::new();
        deep.insert("foo".into(), serde_json::json!(format!("bar-{i}")));
        deep.insert(
            "num".into(),
            if bad {
                serde_json::json!(format!("bad-{i}"))
            } else {
                serde_json::json!(0.5 + (i % 5) as f64 * 0.25)
            },
        );
        deep.insert("bool".into(), serde_json::json!(i % 2 == 0));
        deep.insert(
            "tags".into(),
            serde_json::json!(["prod", format!("tier-{}", i % 4)]),
        );
        deep.insert("endpoint".into(), endpoint);
        if extra {
            deep.insert("extraNested".into(), serde_json::json!(i + 1));
        }

        let mut obj = serde_json::Map::new();
        obj.insert(
            "number".into(),
            serde_json::json!(1.25 + (i % 7) as f64 * 0.25),
        );
        obj.insert(
            "negNumber".into(),
            serde_json::json!(-3.5 - (i % 3) as f64 * 0.5),
        );
        obj.insert("maxNumber".into(), serde_json::json!(99.75));
        obj.insert("string".into(), serde_json::json!(format!("alpha-{i}")));
        obj.insert(
            "longString".into(),
            serde_json::json!("omega-long-payload-value"),
        );
        obj.insert("boolean".into(), serde_json::json!(i % 3 != 0));
        obj.insert("deeplyNested".into(), serde_json::Value::Object(deep));
        if extra {
            obj.insert("extraRoot".into(), serde_json::json!(format!("keep-{i}")));
        }
        items.push(serde_json::Value::Object(obj));
    }
    items
}

fn sg_service(host: String, port: i64, tls: Option<bool>) -> CoreValue {
    let mut fields = vec![
        ("host".into(), CoreValue::Str(host)),
        ("port".into(), CoreValue::Int(BigInt::from(port))),
    ];
    if let Some(t) = tls {
        fields.push(("tls".into(), CoreValue::Bool(t)));
    }
    CoreValue::Object(fields)
}

fn sg_link(source: &str, target: &str) -> CoreValue {
    CoreValue::Object(vec![
        ("source".into(), CoreValue::Str(source.into())),
        ("target".into(), CoreValue::Str(target.into())),
    ])
}

fn sg_doc(services: Vec<(&str, CoreValue)>, links: Vec<CoreValue>) -> CoreValue {
    CoreValue::Object(vec![
        (
            "services".into(),
            CoreValue::Object(
                services
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
            ),
        ),
        ("links".into(), CoreValue::Array(links)),
    ])
}

fn make_service_graph_items(count: usize) -> (Vec<CoreValue>, usize, usize) {
    let mut docs = Vec::with_capacity(count);
    let mut expected_ok = 0usize;
    let mut expected_warnings = 0usize;
    for i in 0..count {
        match i % 4 {
            0 => {
                expected_ok += 1;
                docs.push(sg_doc(
                    vec![
                        (
                            "api",
                            sg_service(format!("api-{i}.local"), 8443, Some(true)),
                        ),
                        (
                            "auth",
                            sg_service(format!("auth-{i}.local"), 8444, Some(true)),
                        ),
                        ("db", sg_service(format!("db-{i}.local"), 5432, None)),
                    ],
                    vec![
                        sg_link("$.services[\"api\"]", "$.services[\"auth\"]"),
                        sg_link("$.services[\"auth\"]", "$.services[\"db\"]"),
                        sg_link("$.services[\"db\"]", "$.services[\"api\"]"),
                    ],
                ));
            }
            1 => {
                expected_ok += 1;
                expected_warnings += 1;
                docs.push(sg_doc(
                    vec![
                        ("api", sg_service(format!("api-{i}.local"), 8080, None)),
                        ("db", sg_service(format!("db-{i}.local"), 5432, None)),
                    ],
                    vec![sg_link("$.services[\"api\"]", "$.services[\"db\"]")],
                ));
            }
            2 => {
                docs.push(sg_doc(
                    vec![
                        ("api", sg_service(format!("api-{i}.local"), 80, Some(true))),
                        ("db", sg_service(format!("db-{i}.local"), 5432, None)),
                    ],
                    vec![
                        sg_link("$.services[\"api\"]", "$.services[\"db\"]"),
                        sg_link("$.services[\"db\"]", "$.services[\"api\"]"),
                    ],
                ));
            }
            _ => {
                expected_ok += 1;
                docs.push(sg_doc(
                    vec![
                        ("api", sg_service(format!("api-{i}.local"), 8080, None)),
                        ("db", sg_service(format!("db-{i}.local"), 5432, None)),
                    ],
                    vec![
                        sg_link("$.services[\"api\"]", "$.services[\"db\"]"),
                        sg_link("$.services[\"db\"]", "$.services[\"api\"]"),
                        sg_link("$.services[\"api\"]", "$.services[\"db\"]"),
                    ],
                ));
            }
        }
    }
    (docs, expected_ok, expected_warnings)
}

fn measure<F: FnMut()>(
    suite: &str,
    mode: &str,
    size: usize,
    items: usize,
    warmups: usize,
    samples: usize,
    mut f: F,
) -> String {
    let mut times = Vec::with_capacity(samples);
    for i in 0..warmups + samples {
        let start = Instant::now();
        f();
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        if i >= warmups {
            times.push(elapsed);
        }
    }
    let mut sorted = times.clone();
    sorted.sort_by(f64::total_cmp);
    let median_ms = sorted[samples / 2];
    let per_item_us = (median_ms * 1000.0) / items as f64;
    let items_per_sec = (items as f64 * 1000.0) / median_ms;
    format!(
        "{{\"suite\":\"{suite}\",\"mode\":\"{mode}\",\"size\":{size},\"items\":{items},\"samples_ms\":{times:?},\"median_ms\":{median_ms},\"per_item_us\":{per_item_us},\"items_per_sec\":{items_per_sec}}}"
    )
}

fn main() {
    let file = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "tests/benchmarks/validator.json".into());
    let config = read_json(&std::fs::read_to_string(file).unwrap())
        .ok()
        .unwrap();
    let Value::JArr(sizes) = json_get(&config, "sizes") else {
        panic!("sizes expected");
    };
    let (warmups, samples) = (
        json_usize(json_get(&config, "warmups")),
        json_usize(json_get(&config, "samples")),
    );

    let loose = build_moltar_schema(true);
    let strict = build_moltar_schema(false);
    let sg = build_service_graph_schema();
    assert!(loose.is_pure_structural);
    assert!(strict.is_pure_structural);
    assert!(!sg.is_pure_structural);

    let core_opts = ParseOptions {
        engine_mode: Some(EngineMode::Core),
    };
    let mut rows = Vec::new();

    for size in sizes.iter().map(json_usize) {
        let valid_items = make_moltar_items(size, false, false);
        let extra_items = make_moltar_items(size, true, false);
        let bad_items = make_moltar_items(size, false, true);

        rows.push(measure(
            "moltar_structural",
            "assert_loose",
            size,
            size,
            warmups,
            samples,
            || {
                let ok = extra_items
                    .iter()
                    .filter(|it| loose.check_ref(it, None))
                    .count();
                assert_eq!(ok, size);
            },
        ));
        rows.push(measure(
            "moltar_structural",
            "assert_strict",
            size,
            size,
            warmups,
            samples,
            || {
                let ok = valid_items
                    .iter()
                    .filter(|it| strict.check_ref(it, None))
                    .count();
                assert_eq!(ok, size);
            },
        ));
        rows.push(measure(
            "moltar_structural",
            "parse_open_auto",
            size,
            size,
            warmups,
            samples,
            || {
                let ok = extra_items
                    .iter()
                    .filter(|it| loose.safe_parse((*it).clone(), None).ok)
                    .count();
                assert_eq!(ok, size);
            },
        ));
        rows.push(measure(
            "moltar_structural",
            "parse_strict_auto",
            size,
            size,
            warmups,
            samples,
            || {
                let ok = valid_items
                    .iter()
                    .filter(|it| strict.safe_parse((*it).clone(), None).ok)
                    .count();
                assert_eq!(ok, size);
            },
        ));
        rows.push(measure(
            "moltar_structural",
            "parse_strict_core",
            size,
            size,
            warmups,
            samples,
            || {
                let ok = valid_items
                    .iter()
                    .filter(|it| strict.safe_parse((*it).clone(), Some(&core_opts)).ok)
                    .count();
                assert_eq!(ok, size);
            },
        ));
        rows.push(measure(
            "moltar_structural",
            "invalid_strict_auto",
            size,
            size,
            warmups,
            samples,
            || {
                let bad = bad_items
                    .iter()
                    .filter(|it| {
                        let r = strict.safe_parse((*it).clone(), None);
                        !r.ok
                            && r.issues.first().is_some_and(|iss| {
                                iss.code.as_deref() == Some("E4001")
                                    && iss.decl_path == "$.deeplyNested.num"
                            })
                    })
                    .count();
                assert_eq!(bad, size);
            },
        ));

        #[cfg(feature = "serde")]
        {
            let serde_valid = make_moltar_serde_items(size, false, false);
            let serde_extra = make_moltar_serde_items(size, true, false);
            let serde_bad = make_moltar_serde_items(size, false, true);

            rows.push(measure(
                "moltar_structural",
                "assert_loose_serde",
                size,
                size,
                warmups,
                samples,
                || {
                    let ok = serde_extra
                        .iter()
                        .filter(|it| loose.check_serde(it, None))
                        .count();
                    assert_eq!(ok, size);
                },
            ));
            rows.push(measure(
                "moltar_structural",
                "assert_strict_serde",
                size,
                size,
                warmups,
                samples,
                || {
                    let ok = serde_valid
                        .iter()
                        .filter(|it| strict.check_serde(it, None))
                        .count();
                    assert_eq!(ok, size);
                },
            ));
            rows.push(measure(
                "moltar_structural",
                "parse_open_serde",
                size,
                size,
                warmups,
                samples,
                || {
                    let ok = serde_extra
                        .iter()
                        .filter(|it| loose.parse_serde(it, None).is_ok())
                        .count();
                    assert_eq!(ok, size);
                },
            ));
            rows.push(measure(
                "moltar_structural",
                "parse_strict_serde",
                size,
                size,
                warmups,
                samples,
                || {
                    let ok = serde_valid
                        .iter()
                        .filter(|it| strict.parse_serde(it, None).is_ok())
                        .count();
                    assert_eq!(ok, size);
                },
            ));
            rows.push(measure(
                "moltar_structural",
                "invalid_strict_serde",
                size,
                size,
                warmups,
                samples,
                || {
                    let bad = serde_bad
                        .iter()
                        .filter(|it| {
                            matches!(strict.parse_serde(it, None), Err(err) if err.issues.first().is_some_and(|iss| iss.code.as_deref() == Some("E4001")))
                        })
                        .count();
                    assert_eq!(bad, size);
                },
            ));
        }

        let sg_items = size.min(200);
        let (sg_docs, expected_ok, expected_warnings) = make_service_graph_items(sg_items);
        rows.push(measure(
            "service_graph",
            "cached_compile",
            size,
            sg_items,
            warmups,
            samples,
            || {
                let mut ok = 0usize;
                let mut warns = 0usize;
                for doc in &sg_docs {
                    let r = sg.safe_parse(doc.clone(), None);
                    if r.ok {
                        ok += 1;
                    }
                    warns += r.warnings.len();
                }
                assert_eq!(ok, expected_ok);
                assert_eq!(warns, expected_warnings);
            },
        ));
        rows.push(measure(
            "service_graph",
            "uncached_compile",
            size,
            sg_items,
            warmups,
            samples,
            || {
                let mut ok = 0usize;
                let mut warns = 0usize;
                for doc in &sg_docs {
                    let compiled = build_service_graph_schema();
                    let r = compiled.safe_parse(doc.clone(), None);
                    if r.ok {
                        ok += 1;
                    }
                    warns += r.warnings.len();
                }
                assert_eq!(ok, expected_ok);
                assert_eq!(warns, expected_warnings);
            },
        ));
    }

    println!("[{}]", rows.join(","));
}
