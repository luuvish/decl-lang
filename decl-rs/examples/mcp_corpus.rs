//! Rust corpus driver for `tests/mcp/cases.json` matching TS `mcp-corpus.ts`.

use std::path::{Path, PathBuf};

use decl_lang::core::{
    compute_model_rule_delta, compute_transition_rule_delta, json_to_core_value,
    normalize_tool_name, parse_ir, parse_transition_ir, verify_audit_chain, AgentWorkspace,
    AuthorityPolicy, CoreValue, DataPolicy, ExtensionPolicy, McpServerCore,
    RegisterArtifactOptions, RuleDelta, RulePolicy, SecretPolicy, ToolSchemaFormat,
    TransitionCompileOptions,
};
use decl_lang::semantics::{js_num_str, json_str, read_json, Value};

const JS_MAX_SAFE_INT: i128 = 9_007_199_254_740_991;
const JS_MIN_SAFE_INT: i128 = -9_007_199_254_740_991;

#[derive(Clone)]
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
            CoreValue::Int(b) => {
                if let Ok(n) = i128::try_from(b) {
                    if (JS_MIN_SAFE_INT..=JS_MAX_SAFE_INT).contains(&n) {
                        return JVal::IntNum(b.to_string());
                    }
                }
                JVal::Str(b.to_string())
            }
            CoreValue::Float(f) => JVal::Float(*f),
            CoreValue::Str(s) => JVal::Str(s.clone()),
            CoreValue::Array(xs) => JVal::Arr(xs.iter().map(JVal::from_core).collect()),
            CoreValue::Object(es) => JVal::Obj(
                es.iter()
                    .map(|(k, v)| (k.clone(), JVal::from_core(v)))
                    .collect(),
            ),
        }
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
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn value_to_core_value(v: &Value) -> CoreValue {
    match v {
        Value::Null => CoreValue::Null,
        Value::Bool(b) => CoreValue::Bool(*b),
        Value::Int(n) => CoreValue::Int(n.to_big()),
        Value::Float(f) => CoreValue::Float(if *f == 0.0 { 0.0 } else { *f }),
        Value::Str(s) => CoreValue::Str(s.to_string()),
        Value::JArr(items) => CoreValue::Array(items.iter().map(value_to_core_value).collect()),
        Value::JObj(entries) => CoreValue::Object(
            entries
                .iter()
                .map(|(k, v)| (k.clone(), value_to_core_value(v)))
                .collect(),
        ),
        other => panic!(
            "unexpected parsed JSON value variant in cases.json: {:?}",
            std::mem::discriminant(other)
        ),
    }
}

fn v_get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    let Value::JObj(entries) = v else {
        return None;
    };
    entries.iter().find(|(k, _)| k == key).map(|(_, val)| val)
}

fn v_str(v: &Value) -> &str {
    let Value::Str(s) = v else {
        panic!("expected JSON string");
    };
    s.as_ref()
}

fn v_bool(v: &Value) -> bool {
    let Value::Bool(b) = v else {
        panic!("expected JSON bool");
    };
    *b
}

fn v_arr(v: &Value) -> &[Value] {
    let Value::JArr(items) = v else {
        panic!("expected JSON array");
    };
    items
}

fn v_str_list(v: &Value) -> Vec<String> {
    v_arr(v).iter().map(|it| v_str(it).to_string()).collect()
}

fn parse_policy_value(v: Option<&Value>) -> Option<AuthorityPolicy> {
    let p_val = v?;
    let mut pol = AuthorityPolicy::default();
    if let Some(rp) = v_get(p_val, "rule_policy") {
        pol.rule_policy = RulePolicy::parse_str(v_str(rp));
    }
    if let Some(frw) = v_get(p_val, "forbid_rule_weakening") {
        pol.forbid_rule_weakening = Some(v_bool(frw));
    }
    if let Some(adv) = v_get(p_val, "advertise_locked_policy_tools") {
        pol.advertise_locked_policy_tools = Some(v_bool(adv));
    }
    if let Some(dp) = v_get(p_val, "data_policy") {
        pol.data_policy = Some(match v_str(dp) {
            "inspect_only" => DataPolicy::InspectOnly,
            _ => DataPolicy::ValidateAndEvaluate,
        });
    }
    if let Some(ep) = v_get(p_val, "extension_policy") {
        let mut ext = ExtensionPolicy::default();
        if let Some(anp) = v_get(ep, "allow_non_portable") {
            ext.allow_non_portable = v_bool(anp);
        }
        if let Some(ae) = v_get(ep, "allowed_extensions") {
            ext.allowed_extensions = v_str_list(ae);
        }
        pol.extension_policy = Some(ext);
    }
    if let Some(sp) = v_get(p_val, "secret_policy") {
        let mut sec = SecretPolicy::default();
        if let Some(adf) = v_get(sp, "allow_dynamic_files") {
            sec.allow_dynamic_files = v_bool(adf);
        }
        if let Some(ar) = v_get(sp, "allowed_roots") {
            sec.allowed_roots = v_str_list(ar);
        }
        if let Some(rp) = v_get(sp, "redact_paths") {
            sec.redact_paths = v_str_list(rp);
        }
        pol.secret_policy = Some(sec);
    }
    Some(pol)
}

fn build_workspace_for_case(root: &Path, c: &Value) -> AgentWorkspace {
    let mut ws = AgentWorkspace::new(parse_policy_value(v_get(c, "policy")));
    if let Some(Value::JObj(models)) = v_get(c, "preload_models") {
        let mut pairs: Vec<(&str, &str)> =
            models.iter().map(|(k, v)| (k.as_str(), v_str(v))).collect();
        pairs.sort_by(|a, b| a.0.cmp(b.0));
        for (id, rel) in pairs {
            let text = std::fs::read_to_string(root.join(rel)).expect("read preload model");
            ws.register_model(
                id,
                text.as_str(),
                Some(&RegisterArtifactOptions {
                    source: Some(rel.to_string()),
                    pinned: Some(true),
                    ..Default::default()
                }),
            )
            .expect("register preload model");
        }
    }
    if let Some(Value::JObj(trs)) = v_get(c, "preload_transitions") {
        let mut pairs: Vec<(&str, &str)> =
            trs.iter().map(|(k, v)| (k.as_str(), v_str(v))).collect();
        pairs.sort_by(|a, b| a.0.cmp(b.0));
        for (id, rel) in pairs {
            let text = std::fs::read_to_string(root.join(rel)).expect("read preload transition");
            ws.register_transition(
                id,
                text.as_str(),
                Some(&RegisterArtifactOptions {
                    source: Some(rel.to_string()),
                    pinned: Some(true),
                    ..Default::default()
                }),
            )
            .expect("register preload transition");
        }
    }
    ws
}

fn rule_delta_to_jval(d: &RuleDelta) -> JVal {
    JVal::Obj(vec![
        ("rule_weakened".into(), JVal::Bool(d.rule_weakened)),
        (
            "reasons".into(),
            JVal::Arr(d.reasons.iter().cloned().map(JVal::Str).collect()),
        ),
        (
            "added_constraints".into(),
            JVal::Arr(d.added_constraints.iter().cloned().map(JVal::Str).collect()),
        ),
        (
            "removed_constraints".into(),
            JVal::Arr(
                d.removed_constraints
                    .iter()
                    .cloned()
                    .map(JVal::Str)
                    .collect(),
            ),
        ),
        (
            "downgraded_severities".into(),
            JVal::Arr(
                d.downgraded_severities
                    .iter()
                    .map(|x| {
                        JVal::Obj(vec![
                            ("id".into(), JVal::Str(x.id.clone())),
                            ("from".into(), JVal::Str(x.from.as_str().into())),
                            ("to".into(), JVal::Str(x.to.as_str().into())),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "loosened_frames".into(),
            JVal::Arr(d.loosened_frames.iter().cloned().map(JVal::Str).collect()),
        ),
        (
            "removed_identities".into(),
            JVal::Arr(
                d.removed_identities
                    .iter()
                    .cloned()
                    .map(JVal::Str)
                    .collect(),
            ),
        ),
        (
            "added_extensions".into(),
            JVal::Arr(d.added_extensions.iter().cloned().map(JVal::Str).collect()),
        ),
    ])
}

fn core_get<'a>(cv: &'a CoreValue, key: &str) -> Option<&'a CoreValue> {
    let CoreValue::Object(entries) = cv else {
        return None;
    };
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn run_case(root: &Path, c: &Value) -> JVal {
    let name = v_str(v_get(c, "name").expect("case name")).to_string();
    let op = v_str(v_get(c, "op").expect("case op"));
    match op {
        "tool_definitions" => {
            let ws = build_workspace_for_case(root, c);
            let fmts = v_get(c, "formats")
                .map(v_str_list)
                .unwrap_or_else(|| vec!["mcp".to_string()]);
            let mut fmt_entries = Vec::new();
            for f in fmts {
                let tsf = match f.as_str() {
                    "openai" => ToolSchemaFormat::OpenAi,
                    "anthropic" => ToolSchemaFormat::Anthropic,
                    _ => ToolSchemaFormat::Mcp,
                };
                fmt_entries.push((f, JVal::from_core(&ws.to_tool_definitions(tsf))));
            }
            JVal::Obj(vec![
                ("name".into(), JVal::Str(name)),
                ("formats".into(), JVal::Obj(fmt_entries)),
            ])
        }
        "alias_normalization" => {
            let raws = v_get(c, "raw_names").map(v_str_list).unwrap_or_default();
            let mappings: Vec<JVal> = raws
                .into_iter()
                .map(|raw| {
                    let canon = match normalize_tool_name(&raw) {
                        Some(s) => JVal::Str(s.to_string()),
                        None => JVal::Null,
                    };
                    JVal::Obj(vec![
                        ("raw".into(), JVal::Str(raw)),
                        ("canonical".into(), canon),
                    ])
                })
                .collect();
            JVal::Obj(vec![
                ("name".into(), JVal::Str(name)),
                ("mappings".into(), JVal::Arr(mappings)),
            ])
        }
        "tool_calls" => {
            let mut ws = build_workspace_for_case(root, c);
            let mut results = Vec::new();
            if let Some(calls) = v_get(c, "calls") {
                for spec in v_arr(calls) {
                    let tool = v_str(v_get(spec, "tool").expect("call tool"));
                    let args_core = if let Some(aj) = v_get(spec, "args_json") {
                        json_to_core_value(v_str(aj)).expect("parse args_json")
                    } else if let Some(a) = v_get(spec, "args") {
                        value_to_core_value(a)
                    } else {
                        CoreValue::Object(Vec::new())
                    };
                    let res = ws.call_tool_core(tool, &args_core);
                    let omit = v_get(spec, "omit_host_int_fields")
                        .map(v_bool)
                        .unwrap_or(false);
                    let mut entry = vec![
                        ("tool".into(), JVal::Str(res.tool.clone())),
                        ("is_error".into(), JVal::Bool(res.is_error)),
                        ("content_json".into(), JVal::Str(res.content_json.clone())),
                    ];
                    if !omit {
                        entry.push(("structured".into(), JVal::from_core(&res.content_core)));
                    } else {
                        let keys = [
                            "ok",
                            "model_id",
                            "kind",
                            "contract_sha256",
                            "portable",
                            "int_precision_loss",
                            "outputs_json",
                            "diagnostics",
                        ];
                        let mut sl = Vec::new();
                        for k in keys {
                            if let Some(v) = core_get(&res.content_core, k) {
                                sl.push((k.to_string(), JVal::from_core(v)));
                            }
                        }
                        entry.push(("structured_lossless".into(), JVal::Obj(sl)));
                    }
                    results.push(JVal::Obj(entry));
                }
            }
            assert!(
                ws.verify_audit_chain(),
                "{name}: audit chain verification failed"
            );
            let valid_chain = verify_audit_chain(&ws.audit_records());
            JVal::Obj(vec![
                ("name".into(), JVal::Str(name)),
                ("audit_chain_valid".into(), JVal::Bool(valid_chain)),
                ("results".into(), JVal::Arr(results)),
            ])
        }
        "register_error" => {
            let mut ws = AgentWorkspace::new(parse_policy_value(v_get(c, "policy")));
            let kind = v_get(c, "kind").map(v_str).unwrap_or("model");
            let id = v_get(c, "id").map(v_str).unwrap_or("artifact");
            let expected_sha = v_get(c, "expected_sha256").map(|v| v_str(v).to_string());
            let art_file = v_get(c, "artifact_file").map(v_str);
            let opts = RegisterArtifactOptions {
                source: Some(art_file.unwrap_or("<inline>").to_string()),
                expected_sha256: expected_sha,
                pinned: None,
            };
            let err_msg = match kind {
                "model" => {
                    let text = if let Some(rel) = art_file {
                        std::fs::read_to_string(root.join(rel)).expect("read artifact_file")
                    } else {
                        v_get(c, "artifact_json")
                            .map(v_str)
                            .unwrap_or("")
                            .to_string()
                    };
                    ws.register_model(id, text.as_str(), Some(&opts))
                        .expect_err("expected model registration error")
                }
                "schema" => {
                    let scv = v_get(c, "schema_obj")
                        .map(value_to_core_value)
                        .unwrap_or_else(|| CoreValue::Object(Vec::new()));
                    let s_id = v_get(c, "id").map(v_str).unwrap_or("schema");
                    let schema_opts = RegisterArtifactOptions {
                        expected_sha256: opts.expected_sha256.clone(),
                        ..Default::default()
                    };
                    ws.register_schema(s_id, &scv, Some(&schema_opts))
                        .expect_err("expected schema registration error")
                }
                _ => {
                    let text = if let Some(rel) = art_file {
                        std::fs::read_to_string(root.join(rel)).expect("read artifact_file")
                    } else {
                        v_get(c, "artifact_json")
                            .map(v_str)
                            .unwrap_or("")
                            .to_string()
                    };
                    let t_id = v_get(c, "id").map(v_str).unwrap_or("transition");
                    ws.register_transition(t_id, text.as_str(), Some(&opts))
                        .expect_err("expected transition registration error")
                }
            };
            assert!(!err_msg.is_empty(), "{name}: expected registration error");
            JVal::Obj(vec![
                ("name".into(), JVal::Str(name)),
                ("rejected".into(), JVal::Bool(true)),
                ("error".into(), JVal::Str(err_msg)),
            ])
        }
        "rule_delta" => {
            let kind = v_get(c, "kind").map(v_str).unwrap_or("model");
            let prev_text = if let Some(pf) = v_get(c, "prev_file") {
                std::fs::read_to_string(root.join(v_str(pf))).expect("read prev_file")
            } else {
                v_get(c, "prev_json").map(v_str).unwrap_or("").to_string()
            };
            let next_text = if let Some(nf) = v_get(c, "next_file") {
                std::fs::read_to_string(root.join(v_str(nf))).expect("read next_file")
            } else {
                v_get(c, "next_json").map(v_str).unwrap_or("").to_string()
            };
            if kind == "model" {
                let p_prev = parse_ir(&prev_text, "<prev>");
                let p_next = parse_ir(&next_text, "<next>");
                assert!(p_prev.ok && p_prev.envelope.is_some());
                assert!(p_next.ok && p_next.envelope.is_some());
                let delta = compute_model_rule_delta(
                    p_prev.envelope.as_ref().expect("prev"),
                    p_next.envelope.as_ref().expect("next"),
                );
                return JVal::Obj(vec![
                    ("name".into(), JVal::Str(name)),
                    ("kind".into(), JVal::Str("model".into())),
                    ("delta".into(), rule_delta_to_jval(&delta)),
                ]);
            }
            let allow_all = TransitionCompileOptions {
                allow_extensions: vec!["*".to_string()],
                ..Default::default()
            };
            let p_prev = parse_transition_ir(&prev_text, Some(&allow_all));
            let p_next = parse_transition_ir(&next_text, Some(&allow_all));
            assert!(p_prev.ok && p_prev.envelope.is_some());
            assert!(p_next.ok && p_next.envelope.is_some());
            let delta = compute_transition_rule_delta(
                p_prev.envelope.as_ref().expect("prev"),
                p_next.envelope.as_ref().expect("next"),
            );
            JVal::Obj(vec![
                ("name".into(), JVal::Str(name)),
                ("kind".into(), JVal::Str("transition".into())),
                ("delta".into(), rule_delta_to_jval(&delta)),
            ])
        }
        "mcp_protocol" => {
            let ws = build_workspace_for_case(root, c);
            let mut server = McpServerCore::new(ws);
            let lines = v_get(c, "request_lines")
                .map(v_str_list)
                .unwrap_or_default();
            let raw_server_info = format!(
                "\"serverInfo\":{{\"name\":\"decl-mcp\",\"version\":\"{}\"}}",
                env!("CARGO_PKG_VERSION")
            );
            let resp_lines: Vec<JVal> = lines
                .iter()
                .map(|line| match server.handle_line(line) {
                    Some(s) => JVal::Str(s.replace(
                        &raw_server_info,
                        "\"serverInfo\":{\"name\":\"decl-mcp\",\"version\":\"<version>\"}",
                    )),
                    None => JVal::Null,
                })
                .collect();
            let chain_valid = verify_audit_chain(&server.workspace.audit_records());
            JVal::Obj(vec![
                ("name".into(), JVal::Str(name)),
                ("audit_chain_valid".into(), JVal::Bool(chain_valid)),
                ("response_lines".into(), JVal::Arr(resp_lines)),
            ])
        }
        other => panic!("unknown mcp corpus op: {other} ({name})"),
    }
}

pub fn run() -> String {
    let root = repo_root();
    let cases_text = std::fs::read_to_string(root.join("tests/mcp/cases.json"))
        .expect("read tests/mcp/cases.json");
    let cases = read_json(&cases_text).unwrap_or_else(|_| panic!("parse tests/mcp/cases.json"));
    let answers: Vec<JVal> = v_arr(&cases).iter().map(|c| run_case(&root, c)).collect();
    JVal::Arr(answers).to_pretty(0)
}

#[allow(dead_code)]
fn main() {
    println!("{}", run());
}
