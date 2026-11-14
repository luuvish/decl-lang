//! The IR corpus (`tests/ir/cases.json`) through the Stage 1 semantic core API
//! (`decl_lang::core`): every case run from the repository root and the answers
//! printed as one JSON array matching `tests/ir/expected.json`.
//!
//!     cargo run --release --example ir_corpus
use decl_lang::core::*;
use decl_lang::semantics::{json_str, read_json, Value};
use indexmap::IndexMap;
use std::path::{Path, PathBuf};

/// The repository root: the crate's parent.
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()
        .unwrap()
}

fn get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::JObj(es) => es.iter().find(|(k, _)| k == key).map(|(_, x)| x),
        _ => None,
    }
}

fn text(v: &Value) -> &str {
    match v {
        Value::Str(s) => s,
        _ => panic!("a string was expected"),
    }
}

fn diags_json(ds: &[CoreDiagnostic]) -> String {
    format!(
        "[{}]",
        ds.iter()
            .map(CoreDiagnostic::to_json)
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn sem_tuples(
    ds: &[CoreDiagnostic],
) -> Vec<(Option<String>, Option<String>, String, String, String)> {
    ds.iter()
        .map(|d| {
            (
                d.code.clone(),
                d.id.clone(),
                d.severity.as_str().to_string(),
                d.message.clone(),
                d.path.clone(),
            )
        })
        .collect()
}

fn named_ref(name: &str) -> IrType {
    t::named(name, vec![], vec![], None)
}

fn build_service_graph_ir() -> IrEnvelope {
    define_model(
        "tests/ir/service_graph.decl",
        |mb| {
            mb.r#type(
                "Port",
                t::range(t::b_int(1), t::b_int(65535), false),
                vec![],
                None,
                true,
            );
            mb.diagnostic(
                "self_link",
                vec![IrTypedParam {
                    name: "host".into(),
                    ty: t::string(),
                }],
                IrSeverity::Error,
                vec![e::text("self link on "), e::t_expr(e::name("host"))],
                true,
            );
            mb.r#type(
                "Service",
                t::record(
                    vec![
                        m::required("host", t::string()),
                        m::defaulted("port", named_ref("Port"), e::int(8080i64)),
                        m::defaulted(
                            "replicas",
                            t::range(t::b_int(1), t::b_int(64), false),
                            e::int(2i64),
                        ),
                        m::defaulted("weight", t::float(), e::float(1.0)),
                        m::derived(
                            "endpoint",
                            None,
                            e::template(vec![
                                e::t_expr(e::name("host")),
                                e::text(":"),
                                e::t_expr(e::name("port")),
                            ]),
                        ),
                        m::derived(
                            "inbound_count",
                            None,
                            e::call(
                                e::member(
                                    e::member(e::name("std"), "array", false),
                                    "count",
                                    false,
                                ),
                                vec![e::referrers("Link", "target")],
                            ),
                        ),
                        m::assert(
                            "scaled",
                            e::bin("<=", e::name("replicas"), e::int(16i64)),
                            Some(m::inline(
                                IrSeverity::Warn,
                                vec![
                                    e::text("replica count "),
                                    e::t_expr(e::name("replicas")),
                                    e::text(" exceeds 16"),
                                ],
                            )),
                        ),
                    ],
                    false,
                ),
                vec![],
                None,
                true,
            );
            mb.r#type(
                "Link",
                t::record(
                    vec![
                        m::required("source", t::r#ref(named_ref("Service"))),
                        m::required("target", t::r#ref(named_ref("Service"))),
                        m::assert(
                            "different_services",
                            e::bin("!=", e::name("source"), e::name("target")),
                            Some(m::ref_tail(
                                "self_link",
                                vec![e::member(e::name("source"), "host", false)],
                            )),
                        ),
                    ],
                    false,
                ),
                vec![],
                None,
                true,
            );
            mb.r#type(
                "Topology",
                t::record(
                    vec![
                        m::required(
                            "services",
                            t::array(named_ref("Service"), None, None, false),
                        ),
                        m::required("links", t::array(named_ref("Link"), None, None, false)),
                        m::defaulted("big_id", t::int(), e::int(9_007_199_254_740_993i64)),
                        m::defaulted("ratio", t::float(), e::float(6.0)),
                    ],
                    false,
                ),
                vec![],
                None,
                true,
            );
            mb.input(
                "topology",
                named_ref("Topology"),
                Some(e::obj(vec![
                    e::kv(
                        "services",
                        e::arr(vec![
                            e::obj(vec![
                                e::kv("host", e::str("api.internal")),
                                e::kv("port", e::int(8080i64)),
                                e::kv("replicas", e::int(2i64)),
                            ]),
                            e::obj(vec![
                                e::kv("host", e::str("db.internal")),
                                e::kv("port", e::int(5432i64)),
                                e::kv("replicas", e::int(1i64)),
                            ]),
                        ]),
                    ),
                    e::kv(
                        "links",
                        e::arr(vec![e::obj(vec![
                            e::kv("source", e::index(e::name("services"), e::int(0i64))),
                            e::kv("target", e::index(e::name("services"), e::int(1i64))),
                        ])]),
                    ),
                ])),
                true,
            );
            mb.r#type(
                "Summary",
                t::record(
                    vec![
                        m::required("endpoints", t::array(t::string(), None, None, false)),
                        m::required("inbound", t::array(t::int(), None, None, false)),
                        m::required("weights", t::array(t::float(), None, None, false)),
                        m::required("big_id", t::int()),
                        m::required("ratio", t::float()),
                    ],
                    false,
                ),
                vec![],
                None,
                true,
            );
            mb.output(
                "demo",
                named_ref("Summary"),
                e::obj(vec![
                    e::kv(
                        "endpoints",
                        e::comp(
                            e::member(e::name("s"), "endpoint", false),
                            vec![e::clause(
                                "s",
                                e::member(e::name("topology"), "services", false),
                                vec![],
                            )],
                        ),
                    ),
                    e::kv(
                        "inbound",
                        e::comp(
                            e::member(e::name("s"), "inbound_count", false),
                            vec![e::clause(
                                "s",
                                e::member(e::name("topology"), "services", false),
                                vec![],
                            )],
                        ),
                    ),
                    e::kv(
                        "weights",
                        e::comp(
                            e::member(e::name("s"), "weight", false),
                            vec![e::clause(
                                "s",
                                e::member(e::name("topology"), "services", false),
                                vec![],
                            )],
                        ),
                    ),
                    e::kv("big_id", e::member(e::name("topology"), "big_id", false)),
                    e::kv("ratio", e::member(e::name("topology"), "ratio", false)),
                ]),
                true,
            );
        },
        None,
        vec![],
    )
}

fn run_case(case: &Value) -> String {
    let name_str = text(get(case, "name").expect("case name"));
    let op = text(get(case, "op").expect("case op"));
    let name_json = json_str(name_str);

    let out = match op {
        "ir_roundtrip" => {
            let src_path = text(get(case, "source").unwrap());
            let src_text = std::fs::read_to_string(src_path).unwrap();
            let src_res = source_to_ir(&src_text, src_path);
            if !src_res.ok {
                format!(
                    "{{\"name\":{name_json},\"ok\":false,\"portable\":false,\"roundtrip_idempotent\":false,\"builder_ir_matches\":false}}"
                )
            } else {
                let env = src_res.envelope.unwrap();
                let wire = serialize_ir(&env).unwrap();
                let reparsed = parse_ir(&wire, src_path);
                let roundtrip_idempotent = reparsed.ok
                    && reparsed
                        .envelope
                        .as_ref()
                        .and_then(|e| serialize_ir(e).ok())
                        .as_deref()
                        == Some(wire.as_str());
                let stripped_wire = serialize_ir(&strip_ir_origins(&env)).unwrap();
                let builder_wire = serialize_ir(&build_service_graph_ir()).unwrap();
                let builder_ir_matches = stripped_wire == builder_wire;
                let portable = env.extensions.is_empty();
                let ok = src_res.ok && roundtrip_idempotent && builder_ir_matches;
                format!(
                    "{{\"name\":{name_json},\"ok\":{ok},\"portable\":{portable},\"roundtrip_idempotent\":{roundtrip_idempotent},\"builder_ir_matches\":{builder_ir_matches}}}"
                )
            }
        }
        "eval_default" => {
            let src_path = text(get(case, "source").unwrap());
            let src_text = std::fs::read_to_string(src_path).unwrap();
            let src_res = source_to_ir(&src_text, src_path);
            let src_comp = compile_model(
                src_res.envelope.as_ref().unwrap(),
                &CompileOptions::default(),
            );
            let bld_ir = build_service_graph_ir();
            let bld_comp = compile_model(&bld_ir, &CompileOptions::default());
            if !src_comp.ok || !bld_comp.ok {
                format!(
                    "{{\"name\":{name_json},\"ok\":false,\"portable\":false,\"builder_matches\":false,\"demo_json\":\"\"}}"
                )
            } else {
                let src_ev = src_comp
                    .model
                    .unwrap()
                    .evaluate(&EvaluateOptions::default());
                let bld_ev = bld_comp
                    .model
                    .unwrap()
                    .evaluate(&EvaluateOptions::default());
                let s_demo = src_ev.outputs_json.get("demo").cloned().unwrap_or_default();
                let b_demo = bld_ev.outputs_json.get("demo").cloned().unwrap_or_default();
                let builder_matches = src_ev.ok && bld_ev.ok && s_demo == b_demo;
                let ok = src_ev.ok && builder_matches;
                format!(
                    "{{\"name\":{name_json},\"ok\":{ok},\"portable\":{},\"builder_matches\":{builder_matches},\"demo_json\":{}}}",
                    src_ev.portable,
                    json_str(&s_demo)
                )
            }
        }
        "validate_bound" => {
            let src_path = text(get(case, "source").unwrap());
            let src_text = std::fs::read_to_string(src_path).unwrap();
            let src_res = source_to_ir(&src_text, src_path);
            let src_comp = compile_model(
                src_res.envelope.as_ref().unwrap(),
                &CompileOptions::default(),
            );
            let bld_ir = build_service_graph_ir();
            let bld_comp = compile_model(&bld_ir, &CompileOptions::default());
            let mut inputs = IndexMap::new();
            inputs.insert(
                "topology".to_string(),
                CoreInput::Json(text(get(case, "input_json").unwrap()).to_string()),
            );
            let src_val = src_comp.model.unwrap().validate(&inputs);
            let bld_val = bld_comp.model.unwrap().validate(&inputs);
            let builder_diags_match = src_val.ok == bld_val.ok
                && sem_tuples(&src_val.diagnostics) == sem_tuples(&bld_val.diagnostics);
            format!(
                "{{\"name\":{name_json},\"ok\":{},\"portable\":{},\"builder_diags_match\":{builder_diags_match},\"diagnostics\":{}}}",
                src_val.ok,
                src_val.portable,
                diags_json(&src_val.diagnostics)
            )
        }
        "lossless_value_input" => {
            let src_path = text(get(case, "source").unwrap());
            let src_text = std::fs::read_to_string(src_path).unwrap();
            let src_res = source_to_ir(&src_text, src_path);
            let comp = compile_model(
                src_res.envelope.as_ref().unwrap(),
                &CompileOptions::default(),
            );
            let val_input = CoreInput::Value(cv::obj(vec![
                (
                    "services".into(),
                    cv::arr(vec![cv::obj(vec![
                        ("host".into(), cv::str("api.internal")),
                        ("port".into(), cv::int(8080i64)),
                        ("replicas".into(), cv::int(2i64)),
                        ("weight".into(), cv::float(6.0).unwrap()),
                    ])]),
                ),
                ("links".into(), cv::arr(vec![])),
                ("big_id".into(), cv::int(9_007_199_254_740_993i64)),
                ("ratio".into(), cv::float(6.0).unwrap()),
            ]));
            let mut inputs = IndexMap::new();
            inputs.insert("topology".into(), val_input);
            let ev = comp.model.unwrap().evaluate(&EvaluateOptions {
                inputs,
                outputs: vec![],
            });
            let val_json = ev
                .outputs_value
                .get("demo")
                .and_then(|v| core_value_to_json(v).ok())
                .unwrap_or_default();
            let demo_json = ev.outputs_json.get("demo").cloned().unwrap_or_default();
            let matches_outputs_json = ev.ok && val_json == demo_json;
            let ok = ev.ok && matches_outputs_json;
            format!(
                "{{\"name\":{name_json},\"ok\":{ok},\"portable\":{},\"matches_outputs_json\":{matches_outputs_json},\"demo_json\":{}}}",
                ev.portable,
                json_str(&demo_json)
            )
        }
        "programmatic_no_e4052" => {
            let env = define_model(
                "<mem>",
                |mb| {
                    mb.input("flag", t::nullable(t::bool()), Some(e::null()), true);
                    mb.input("gate", t::bool(), Some(e::bool(true)), true);
                    mb.output(
                        "allowed",
                        t::bool(),
                        e::bin(
                            "&&",
                            e::bin("??", e::name("flag"), e::bool(true)),
                            e::name("gate"),
                        ),
                        true,
                    );
                },
                None,
                vec![],
            );
            let comp = compile_model(&env, &CompileOptions::default());
            let model = comp.model.unwrap();
            let def_ev = model.evaluate(&EvaluateOptions::default());
            let mut ovr_in = IndexMap::new();
            ovr_in.insert("flag".into(), CoreInput::Json("false".into()));
            let ovr_ev = model.evaluate(&EvaluateOptions {
                inputs: ovr_in,
                outputs: vec![],
            });
            let ok = def_ev.ok && ovr_ev.ok;
            let def_json = def_ev
                .outputs_json
                .get("allowed")
                .cloned()
                .unwrap_or_default();
            let ovr_json = ovr_ev
                .outputs_json
                .get("allowed")
                .cloned()
                .unwrap_or_default();
            format!(
                "{{\"name\":{name_json},\"ok\":{ok},\"portable\":{},\"compile_diagnostics\":{},\"default_allowed_json\":{},\"override_allowed_json\":{}}}",
                comp.portable,
                diags_json(&comp.diagnostics),
                json_str(&def_json),
                json_str(&ovr_json)
            )
        }
        "universe_ir" => {
            let entry_path = text(get(case, "entry").unwrap());
            let outputs: Vec<String> = match get(case, "outputs") {
                Some(Value::JArr(items)) => items.iter().map(|v| text(v).to_string()).collect(),
                _ => vec![],
            };
            let u_res = universe_to_ir(entry_path);
            let env = u_res.envelope.unwrap();
            let stripped = strip_ir_origins(&env);
            let wire = serialize_ir(&stripped).unwrap();
            let reparsed = parse_ir(&wire, &stripped.entry);
            let roundtrip_idempotent = reparsed.ok
                && reparsed
                    .envelope
                    .as_ref()
                    .and_then(|e| serialize_ir(e).ok())
                    .as_deref()
                    == Some(wire.as_str());
            let comp = compile_model(
                reparsed.envelope.as_ref().unwrap(),
                &CompileOptions::default(),
            );
            let ev = comp.model.unwrap().evaluate(&EvaluateOptions {
                inputs: IndexMap::new(),
                outputs,
            });
            let ok = comp.ok && ev.ok && roundtrip_idempotent;
            let mod_ids = format!(
                "[{}]",
                stripped
                    .modules
                    .iter()
                    .map(|m| json_str(&m.id))
                    .collect::<Vec<_>>()
                    .join(",")
            );
            let prod_json = ev.outputs_json.get("prod").cloned().unwrap_or_default();
            format!(
                "{{\"name\":{name_json},\"ok\":{ok},\"portable\":{},\"entry\":{},\"module_ids\":{mod_ids},\"roundtrip_idempotent\":{roundtrip_idempotent},\"prod_json\":{}}}",
                ev.portable,
                json_str(&stripped.entry),
                json_str(&prod_json)
            )
        }
        "inspect" => {
            let src_path = text(get(case, "source").unwrap());
            let src_text = std::fs::read_to_string(src_path).unwrap();
            let src_res = source_to_ir(&src_text, src_path);
            let comp = compile_model(
                src_res.envelope.as_ref().unwrap(),
                &CompileOptions::default(),
            );
            let model = comp.model.unwrap();
            format!(
                "{{\"name\":{name_json},\"ok\":true,\"summary\":{}}}",
                model.inspect().to_json()
            )
        }
        "parse_ir_raw" => {
            let file = text(get(case, "file").unwrap());
            let raw = text(get(case, "raw").unwrap());
            let res = parse_ir(raw, file);
            format!(
                "{{\"name\":{name_json},\"ok\":{},\"diagnostics\":{}}}",
                res.ok,
                diags_json(&res.diagnostics)
            )
        }
        "compile_raw" => {
            let file = text(get(case, "file").unwrap());
            let raw = text(get(case, "raw").unwrap());
            let parsed = parse_ir(raw, file);
            let env = parsed.envelope.unwrap();
            let denied = compile_model(&env, &CompileOptions::default());
            let permitted = compile_model(
                &env,
                &CompileOptions {
                    allow_extensions: vec!["host.db".into()],
                },
            );
            format!(
                "{{\"name\":{name_json},\"ok\":{},\"portable\":{},\"permitted_ok\":{},\"permitted_portable\":{},\"diagnostics\":{}}}",
                denied.ok,
                denied.portable,
                permitted.ok,
                permitted.portable,
                diags_json(&denied.diagnostics)
            )
        }
        other => panic!("unknown IR corpus op: {other} ({name_str})"),
    };

    let root = json_str(&repo_root().to_string_lossy());
    out.replace(&root[1..root.len() - 1], "<root>")
}

/// Every IR corpus case's answer as one JSON array.
pub fn run() -> String {
    let root = repo_root();
    std::env::set_current_dir(&root).unwrap();
    let src = std::fs::read_to_string(root.join("tests/ir/cases.json")).unwrap();
    let Ok(Value::JArr(cases)) = read_json(&src) else {
        panic!("tests/ir/cases.json must be a JSON array")
    };
    format!(
        "[{}]",
        cases.iter().map(run_case).collect::<Vec<_>>().join(",\n")
    )
}

fn main() {
    println!("{}", run());
}
