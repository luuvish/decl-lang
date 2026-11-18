//! Integration tests for the Stage 4 Rust Agent Workspace & MCP Server.

mod common;

use std::io::Write;
use std::process::{Command, Stdio};

use decl_lang::core::{
    assert_rule, connect_mcp_server, expr, json_to_core_value, tpl, verify_audit_chain,
    AgentWorkspace, AssertTail, AuthorityPolicy, CoreValue, DerivedSpec, IntOptions, IrSeverity,
    ObjectOptions, ObjectRules, RegisterArtifactOptions, RulePolicy, StringOptions,
    TemplateFragment, Type, TypeCompiler,
};
use indexmap::IndexMap;
use num_bigint::BigInt;

fn core_obj(entries: Vec<(&str, CoreValue)>) -> CoreValue {
    CoreValue::Object(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

fn core_get<'a>(cv: &'a CoreValue, key: &str) -> Option<&'a CoreValue> {
    let CoreValue::Object(entries) = cv else {
        return None;
    };
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

#[test]
fn corpus_matches_expected_json() {
    let rendered = common::mcp_corpus::run();
    let expected = std::fs::read_to_string(common::root().join("tests/mcp/expected.json"))
        .expect("expected.json");
    assert_eq!(format!("{rendered}\n"), expected);
}

#[test]
fn mcp_rs_maintains_zero_parser_and_zero_fs_isolation() {
    let src = std::fs::read_to_string(common::root().join("decl-rs/src/mcp.rs"))
        .expect("read decl-rs/src/mcp.rs");
    for (idx, line) in src.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") {
            continue;
        }
        for forbidden in ["crate::parse", "tree_sitter", "std::fs"] {
            assert!(
                !trimmed.contains(forbidden),
                "decl-rs/src/mcp.rs:{} must not reference {forbidden}",
                idx + 1
            );
        }
    }

    // Run AgentWorkspace + connect_mcp_server with zero parser initialization
    let box_ty = Type::object(
        IndexMap::from([(
            "port".to_string(),
            Type::integer(IntOptions {
                minimum: Some(BigInt::from(1)),
                maximum: Some(BigInt::from(65535)),
                ..Default::default()
            }),
        )]),
        ObjectOptions {
            name: Some("Box".to_string()),
            additional_properties: false,
            ..Default::default()
        },
    );
    let compiled = TypeCompiler::compile(&box_ty, None).expect("compile Box");
    let mut ws = AgentWorkspace::new(None);
    ws.register_schema("box", &compiled, None)
        .expect("register schema");
    let res = ws.call_tool_core(
        "model_validate",
        &core_obj(vec![
            ("model_id", CoreValue::Str("box".into())),
            (
                "value",
                core_obj(vec![("port", CoreValue::Int(70000.into()))]),
            ),
        ]),
    );
    assert!(!res.is_error);
    assert_eq!(
        core_get(&res.content_core, "ok"),
        Some(&CoreValue::Bool(false))
    );

    let mut out_lines = Vec::new();
    {
        let mut on_line = connect_mcp_server(ws, |line| out_lines.push(line.to_string()));
        on_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
    }
    assert_eq!(out_lines.len(), 1);
    let parsed = json_to_core_value(&out_lines[0]).expect("parse tools/list response");
    assert!(core_get(&parsed, "result").is_some());
}

#[test]
fn in_process_compiled_schema_json_schema_and_connect_mcp_server() {
    let port_schema = Type::object_with(
        IndexMap::from([
            ("name".to_string(), Type::string(StringOptions::default())),
            (
                "vlan".to_string(),
                Type::integer(IntOptions {
                    minimum: Some(BigInt::from(1)),
                    maximum: Some(BigInt::from(4094)),
                    ..Default::default()
                }),
            ),
        ]),
        |s| {
            let mut derived: IndexMap<String, DerivedSpec> = IndexMap::new();
            derived.insert(
                "effective_vlan".to_string(),
                (Type::integer(IntOptions::default()), s.field("vlan")).into(),
            );
            derived.insert(
                "label".to_string(),
                (
                    Type::string(StringOptions::default()),
                    tpl([
                        TemplateFragment::Expr(s.field("name")),
                        TemplateFragment::Text(":".into()),
                        TemplateFragment::Expr(s.field("vlan")),
                    ]),
                )
                    .into(),
            );
            ObjectRules {
                derived,
                asserts: vec![assert_rule(
                    "no_reserved_vlan",
                    expr::name("effective_vlan").ne(1002),
                    Some(AssertTail::template_with(
                        IrSeverity::Error,
                        tpl([
                            TemplateFragment::Text("vlan ".into()),
                            TemplateFragment::Expr(s.field("vlan")),
                            TemplateFragment::Text(" is reserved".into()),
                        ]),
                    )),
                )],
                ..Default::default()
            }
        },
        ObjectOptions {
            name: Some("PortConfig".to_string()),
            ..Default::default()
        },
    );
    let compiled_schema = TypeCompiler::compile(&port_schema, None).expect("compile PortSchema");

    let mut ws = AgentWorkspace::new(Some(AuthorityPolicy {
        rule_policy: Some(RulePolicy::Locked),
        ..Default::default()
    }));
    let r1 = ws
        .register_schema("port_schema", &compiled_schema, None)
        .expect("register port_schema");
    let raw_schema = json_to_core_value(
        r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":{"count":{"type":"integer","minimum":1}},"required":["count"],"additionalProperties":false}"#,
    )
    .expect("raw schema json");
    let r2 = ws
        .register_schema("raw_json_schema", &raw_schema, None)
        .expect("register raw schema");
    assert!(r1.portable);
    assert!(r2.portable);

    // Explain on CompiledSchema strips `__value` cleanly and filters derived/editable
    let bad = ws.call_tool_core(
        "model_explain",
        &core_obj(vec![
            ("model_id", CoreValue::Str("port_schema".into())),
            (
                "value",
                core_obj(vec![
                    ("name", CoreValue::Str("eth0".into())),
                    ("vlan", CoreValue::Int(1002.into())),
                ]),
            ),
        ]),
    );
    assert!(!bad.is_error);
    assert_eq!(
        core_get(&bad.content_core, "ok"),
        Some(&CoreValue::Bool(false))
    );
    let Some(CoreValue::Array(editable)) = core_get(&bad.content_core, "editable_inputs") else {
        panic!("expected editable_inputs");
    };
    let Some(CoreValue::Array(non_editable)) = core_get(&bad.content_core, "non_editable_slots")
    else {
        panic!("expected non_editable_slots");
    };
    assert!(editable
        .iter()
        .any(|e| core_get(e, "member") == Some(&CoreValue::Str("vlan".into()))));
    assert!(non_editable.iter().any(|e| {
        core_get(e, "member") == Some(&CoreValue::Str("effective_vlan".into()))
            && core_get(e, "member_kind") == Some(&CoreValue::Str("derived".into()))
    }));

    // Raw Draft 2020-12 JSON Schema validates cleanly
    let raw_bad = ws.call_tool_core(
        "model.validate",
        &core_obj(vec![
            ("model_id", CoreValue::Str("raw_json_schema".into())),
            ("value", core_obj(vec![("count", CoreValue::Int(0.into()))])),
        ]),
    );
    assert_eq!(
        core_get(&raw_bad.content_core, "ok"),
        Some(&CoreValue::Bool(false))
    );
    let raw_ok = ws.call_tool_core(
        "model.validate",
        &core_obj(vec![
            ("model_id", CoreValue::Str("raw_json_schema".into())),
            ("value", core_obj(vec![("count", CoreValue::Int(5.into()))])),
        ]),
    );
    assert_eq!(
        core_get(&raw_ok.content_core, "ok"),
        Some(&CoreValue::Bool(true))
    );

    // connect_mcp_server transport + transition resource
    let tr_text =
        std::fs::read_to_string(common::root().join("tests/mcp/fabric_ops.transition.json"))
            .expect("read fabric_ops");
    ws.register_transition(
        "fabric_ops",
        tr_text.as_str(),
        Some(&RegisterArtifactOptions {
            pinned: Some(true),
            ..Default::default()
        }),
    )
    .expect("register fabric_ops");

    let mut sent = Vec::new();
    {
        let mut on_line = connect_mcp_server(ws, |line| sent.push(line.to_string()));
        on_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        on_line(
            r#"{"jsonrpc":"2.0","id":9,"method":"resources/read","params":{"uri":"decl://transitions/fabric_ops/summary"}}"#,
        );
    }
    assert_eq!(sent.len(), 1);
    let res9 = json_to_core_value(&sent[0]).expect("parse resource read");
    let contents = core_get(&res9, "result")
        .and_then(|r| core_get(r, "contents"))
        .expect("contents");
    let CoreValue::Array(c_items) = contents else {
        panic!("expected contents array");
    };
    let Some(CoreValue::Str(text)) = core_get(&c_items[0], "text") else {
        panic!("expected text");
    };
    assert!(text.contains("reassign_uplink"));
}

#[test]
fn audit_record_hash_chain_detects_tampering_and_truncation() {
    let mut ws = AgentWorkspace::new(Some(AuthorityPolicy {
        rule_policy: Some(RulePolicy::Locked),
        ..Default::default()
    }));
    let ir_text = std::fs::read_to_string(common::root().join("tests/mcp/fabric.ir.json"))
        .expect("read fabric IR");
    ws.register_model(
        "fabric",
        ir_text.as_str(),
        Some(&RegisterArtifactOptions {
            source: Some("fabric.ir.json".into()),
            ..Default::default()
        }),
    )
    .expect("register fabric");
    ws.call_tool_core("registry_list", &core_obj(vec![]));
    ws.call_tool_core(
        "model_describe",
        &core_obj(vec![("model_id", CoreValue::Str("fabric".into()))]),
    );
    ws.call_tool_core(
        "policy_register_model",
        &core_obj(vec![
            ("model_id", CoreValue::Str("tamper".into())),
            ("model_ir_json", CoreValue::Str(ir_text)),
        ]),
    );

    let records = ws.audit_records();
    assert_eq!(records.len(), 4);
    assert!(ws.verify_audit_chain());
    assert!(verify_audit_chain(&records));

    let mut tampered = records.clone();
    tampered[3].status = "allowed".to_string();
    assert!(!verify_audit_chain(&tampered));

    let truncated = records[1..].to_vec();
    assert!(!verify_audit_chain(&truncated));

    let mut broken_seq = records;
    broken_seq[1].seq = 9;
    assert!(!verify_audit_chain(&broken_seq));
}

#[test]
fn decl_mcp_cli_flags_preload_pin_and_sessions() {
    let root = common::root();
    let decl_bin = env!("CARGO_BIN_EXE_decl");

    let ver = Command::new(decl_bin)
        .args(["mcp", "--version"])
        .current_dir(&root)
        .output()
        .expect("run decl mcp --version");
    assert_eq!(ver.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&ver.stdout).starts_with("decl-mcp "));

    let help = Command::new(decl_bin)
        .args(["mcp", "--help"])
        .current_dir(&root)
        .output()
        .expect("run decl mcp --help");
    assert_eq!(help.status.code(), Some(0));
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(help_out.contains("--model [id=]path"));
    assert!(help_out.contains("--pin [id=]sha256"));

    let bad_pin = Command::new(decl_bin)
        .args([
            "mcp",
            "--model",
            "tests/mcp/fabric.ir.json",
            "--pin",
            &"0".repeat(64),
        ])
        .current_dir(&root)
        .output()
        .expect("run bad pin");
    assert_eq!(bad_pin.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad_pin.stderr).contains("AUTH_HASH_MISMATCH"));

    // Preload both a `.decl` source file and a `.schema.json` file over stdio
    let scratch = common::temp_dir("mcp-cli");
    let decl_file = scratch.join("port.decl");
    std::fs::write(
        &decl_file,
        [
            "type Port = {",
            "    id: string",
            "    speed: int",
            "    assert speed_range: speed >= 1 && speed <= 100",
            "}",
            "type Summary = { id: string, doubled: int }",
            "input port: Port",
            "export output summary: Summary = { id: port.id, doubled: port.speed * 2 }",
            "",
        ]
        .join("\n"),
    )
    .expect("write port.decl");

    let schema_file = scratch.join("quota.schema.json");
    std::fs::write(
        &schema_file,
        r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":{"limit":{"type":"integer","minimum":1}},"required":["limit"],"additionalProperties":false}"#,
    )
    .expect("write quota.schema.json");

    let stdin_data = [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"model_evaluate","arguments":{"model_id":"port","inputs":{"port":{"id":"p0","speed":25}}}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"model_validate","arguments":{"model_id":"quota","value":{"limit":0}}}}"#,
    ]
    .join("\n")
        + "\n";

    let mut child = Command::new(decl_bin)
        .args([
            "mcp",
            "--model",
            decl_file.to_str().unwrap(),
            "--model",
            schema_file.to_str().unwrap(),
        ])
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mixed decl mcp");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_data.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_dir_all(&scratch);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout_str = String::from_utf8(out.stdout).expect("utf8 stdout");
    let lines: Vec<&str> = stdout_str.trim_end().split('\n').collect();
    assert_eq!(lines.len(), 2);
    let l0 = json_to_core_value(lines[0]).unwrap();
    let l1 = json_to_core_value(lines[1]).unwrap();
    assert_eq!(
        core_get(&l0, "result")
            .and_then(|r| core_get(r, "structuredContent"))
            .and_then(|s| core_get(s, "outputs"))
            .and_then(|o| core_get(o, "summary"))
            .and_then(|m| core_get(m, "doubled")),
        Some(&CoreValue::Int(50.into()))
    );
    assert_eq!(
        core_get(&l1, "result")
            .and_then(|r| core_get(r, "structuredContent"))
            .and_then(|s| core_get(s, "ok")),
        Some(&CoreValue::Bool(false))
    );

    // Byte-for-byte replay of scripted corpus sessions
    for rel in [
        "tests/mcp/sessions/repair_loop.json",
        "tests/mcp/sessions/authority_gate.json",
    ] {
        let sess_text = std::fs::read_to_string(root.join(rel)).expect("read session");
        let sess =
            decl_lang::semantics::read_json(&sess_text).unwrap_or_else(|_| panic!("parse session"));
        let args = match common::get(&sess, "args") {
            Some(decl_lang::semantics::Value::JArr(xs)) => xs
                .iter()
                .map(|x| match x {
                    decl_lang::semantics::Value::Str(s) => s.to_string(),
                    _ => panic!("expected str arg"),
                })
                .collect::<Vec<_>>(),
            _ => panic!("missing args"),
        };
        let stdin_lines = match common::get(&sess, "stdin_lines") {
            Some(decl_lang::semantics::Value::JArr(xs)) => xs
                .iter()
                .map(|x| match x {
                    decl_lang::semantics::Value::Str(s) => s.to_string(),
                    _ => panic!("expected str stdin line"),
                })
                .collect::<Vec<_>>(),
            _ => panic!("missing stdin_lines"),
        };
        let expected_lines = match common::get(&sess, "expected_stdout_lines") {
            Some(decl_lang::semantics::Value::JArr(xs)) => xs
                .iter()
                .map(|x| match x {
                    decl_lang::semantics::Value::Str(s) => {
                        s.replace("<version>", env!("CARGO_PKG_VERSION"))
                    }
                    _ => panic!("expected str stdout line"),
                })
                .collect::<Vec<_>>(),
            _ => panic!("missing expected_stdout_lines"),
        };

        let mut ch = Command::new(decl_bin)
            .args(&args)
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn session");
        let input_bytes = format!("{}\n", stdin_lines.join("\n"));
        ch.stdin
            .take()
            .unwrap()
            .write_all(input_bytes.as_bytes())
            .unwrap();
        let sout = ch.wait_with_output().unwrap();
        assert_eq!(sout.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&sout.stderr), "");
        let expected_out = format!("{}\n", expected_lines.join("\n"));
        assert_eq!(
            String::from_utf8_lossy(&sout.stdout),
            expected_out,
            "session mismatch for {rel}"
        );
    }
}

#[cfg(feature = "serde")]
#[test]
fn serde_tool_adapters_roundtrip() {
    let mut ws = AgentWorkspace::new(None);
    let ir_text = std::fs::read_to_string(common::root().join("tests/mcp/fabric.ir.json"))
        .expect("read fabric IR");
    ws.register_model("fabric", ir_text.as_str(), None)
        .expect("register fabric");
    let raw_schema = serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": { "n": { "type": "integer", "minimum": 1 } },
        "required": ["n"],
        "additionalProperties": false
    });
    ws.register_schema_serde("num", &raw_schema, None)
        .expect("register serde schema");
    let defs = ws.to_tool_definitions_serde(decl_lang::core::ToolSchemaFormat::OpenAi);
    assert!(defs.as_array().is_some_and(|a| !a.is_empty()));
    let res = ws.call_tool_serde(
        "model_validate",
        &serde_json::json!({ "model_id": "num", "value": { "n": 3 } }),
    );
    assert!(!res.is_error);
    assert_eq!(
        core_get(&res.content_core, "ok"),
        Some(&CoreValue::Bool(true))
    );
}
