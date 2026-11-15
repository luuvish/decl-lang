//! Integration tests for the Stage 3 Rust state transition engine.

mod common;

use std::path::PathBuf;

use decl_lang::core::{
    compile_transition, core_value_to_json, expr, parse_transition_ir, resolve_ref,
    ApplyTransitionOptions, BaseOptions, CheckInvariantsOptions, CheckTransitionOptions, CoreValue,
    FromCoreValue, IntOptions, IrSeverity, ObjectOptions, PathSeg, RefPath, SchemaIssue,
    StringOptions, Transition, TransitionDefineSpec, Type,
};
use indexmap::IndexMap;
use num_bigint::BigInt;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace parent")
        .to_path_buf()
}

fn core_obj(entries: Vec<(&str, CoreValue)>) -> CoreValue {
    CoreValue::Object(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

#[test]
fn corpus_matches_expected_json() {
    let rendered = common::transition_corpus::run();
    let expected = std::fs::read_to_string(repo_root().join("tests/transition/expected.json"))
        .expect("read tests/transition/expected.json");
    assert_eq!(format!("{rendered}\n"), expected);
}

#[test]
fn fixture_ir_roundtrip_and_define_convergence() {
    let root = repo_root();
    let topo_json = std::fs::read_to_string(root.join("tests/transition/topology.transition.json"))
        .expect("read topology fixture");
    let topo_parsed = parse_transition_ir(&topo_json, None);
    assert!(topo_parsed.ok, "parse diags: {:?}", topo_parsed.diagnostics);
    let topo_fixture = compile_transition(topo_parsed.envelope.as_ref().unwrap(), None)
        .expect("compile topology IR");

    let topo_defined = common::transition_corpus::build_topology_transition_contract();
    let topo_defined_ir = topo_defined
        .serialize_ir()
        .expect("serialize defined topology IR");
    let topo_defined_parsed = parse_transition_ir(&topo_defined_ir, None);
    assert!(
        topo_defined_parsed.ok,
        "parse diags: {:?}",
        topo_defined_parsed.diagnostics
    );
    let topo_reloaded = compile_transition(topo_defined_parsed.envelope.as_ref().unwrap(), None)
        .expect("recompile defined topology IR");

    assert_eq!(
        topo_fixture.inspect().transition_names,
        topo_reloaded.inspect().transition_names
    );
    assert_eq!(
        topo_fixture.inspect().state_type,
        topo_reloaded.inspect().state_type
    );
    assert_eq!(
        topo_fixture.inspect().identities.len(),
        topo_reloaded.inspect().identities.len()
    );

    let state = core_obj(vec![
        (
            "services",
            CoreValue::Array(vec![core_obj(vec![
                ("id", CoreValue::Str("gw".into())),
                ("host", CoreValue::Str("10.0.0.1".into())),
                ("port", CoreValue::Int(BigInt::from(8080))),
                ("replicas", CoreValue::Int(BigInt::from(2))),
                ("revision", CoreValue::Int(BigInt::from(1))),
            ])]),
        ),
        ("links", CoreValue::Array(vec![])),
    ]);
    let event = core_obj(vec![
        ("type", CoreValue::Str("scale_service".into())),
        ("service_id", CoreValue::Str("gw".into())),
        ("replicas", CoreValue::Int(BigInt::from(4))),
    ]);

    let res_fix = topo_fixture.apply(state.clone(), event.clone(), None);
    let res_def = topo_defined.apply(state.clone(), event.clone(), None);
    let res_rel = topo_reloaded.apply(state, event, None);
    assert!(res_fix.ok, "issues: {:?}", res_fix.issues);
    assert_eq!(res_fix.ok, res_def.ok);
    assert_eq!(res_fix.ok, res_rel.ok);
    assert_eq!(res_fix.after_hash, res_def.after_hash);
    assert_eq!(res_fix.after_hash, res_rel.after_hash);

    // Router ports & strict invariants contracts serialize, re-parse, and inspect cleanly.
    for (fixture_path, built) in [
        (
            "tests/transition/router_ports.transition.json",
            common::transition_corpus::build_router_ports_contract(),
        ),
        (
            "tests/transition/invariants_strict.transition.json",
            common::transition_corpus::build_strict_invariants_contract(),
        ),
    ] {
        let fix_text = std::fs::read_to_string(root.join(fixture_path)).expect("read fixture");
        let fix_parsed = parse_transition_ir(&fix_text, None);
        assert!(fix_parsed.ok, "parse diags: {:?}", fix_parsed.diagnostics);
        let fix_compiled = compile_transition(fix_parsed.envelope.as_ref().unwrap(), None).unwrap();
        let def_text = built.serialize_ir().unwrap();
        let def_parsed = parse_transition_ir(&def_text, None);
        assert!(def_parsed.ok, "parse diags: {:?}", def_parsed.diagnostics);
        let def_reloaded = compile_transition(def_parsed.envelope.as_ref().unwrap(), None).unwrap();
        assert_eq!(
            fix_compiled.inspect().state_type,
            def_reloaded.inspect().state_type
        );
        assert_eq!(
            fix_compiled.inspect().identities.len(),
            def_reloaded.inspect().identities.len()
        );
        assert_eq!(
            fix_compiled.inspect().transition_names,
            def_reloaded.inspect().transition_names
        );
    }
}

fn build_bigint_counter_contract() -> decl_lang::core::CompiledTransition {
    let mut state_props = IndexMap::new();
    state_props.insert("counter".into(), Type::bigint(IntOptions::default()));
    let state_ty = Type::object(
        state_props,
        ObjectOptions {
            name: Some("CounterState".into()),
            ..Default::default()
        },
    );

    let mut ev_props = IndexMap::new();
    ev_props.insert("delta".into(), Type::bigint(IntOptions::default()));
    let ev_ty = Type::object(
        ev_props,
        ObjectOptions {
            name: Some("BumpEvent".into()),
            ..Default::default()
        },
    );

    let mut spec = TransitionDefineSpec::new("BigIntCounter", state_ty.clone());
    spec.types.insert("CounterState".into(), state_ty);
    spec.types.insert("BumpEvent".into(), ev_ty.clone());
    spec.transitions.insert(
        "bump".into(),
        Transition::fn_def(
            None,
            None,
            Some(&ev_ty),
            |_| Vec::new(),
            |s| {
                expr::obj(vec![expr::kv(
                    "counter",
                    s.before.prop("counter").add(s.event.prop("delta")),
                )])
            },
            |_| Vec::new(),
        ),
    );
    Transition::define(spec).expect("compile BigIntCounter")
}

#[test]
fn bigint_precision_and_i64_decode_e5008() {
    #[derive(Debug, PartialEq)]
    struct HostCounter {
        counter: i64,
    }
    impl FromCoreValue for HostCounter {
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
            let mut next_path = path.to_vec();
            next_path.push(PathSeg::Key("counter".into()));
            let counter_v = es
                .iter()
                .find(|(k, _)| k == "counter")
                .map(|(_, v)| v)
                .ok_or_else(|| SchemaIssue {
                    code: Some("E4002".into()),
                    id: None,
                    severity: IrSeverity::Error,
                    message: "missing counter".into(),
                    path: next_path.clone(),
                    decl_path: "$.counter".into(),
                })?;
            Ok(Self {
                counter: i64::from_core_value_at(counter_v, &next_path)?,
            })
        }
    }

    let compiled = build_bigint_counter_contract();

    // > 2^53 (still fits in i64) preserves exact integer and decodes to HostCounter.
    let safe_plus_two = BigInt::from(9_007_199_254_740_993i64);
    let res_i64_ok = compiled.apply_as::<HostCounter>(
        core_obj(vec![("counter", CoreValue::Int(safe_plus_two))]),
        core_obj(vec![("delta", CoreValue::Int(BigInt::from(2)))]),
        None,
    );
    assert!(res_i64_ok.ok, "issues: {:?}", res_i64_ok.issues);
    assert_eq!(
        res_i64_ok.after_state,
        Some(HostCounter {
            counter: 9_007_199_254_740_995
        })
    );

    // > u64::MAX preserves exact CoreValue::Int(BigInt) in apply()...
    let above_u64: BigInt = "18446744073709551617".parse().unwrap();
    let res_core = compiled.apply(
        core_obj(vec![("counter", CoreValue::Int(above_u64))]),
        core_obj(vec![("delta", CoreValue::Int(BigInt::from(1)))]),
        None,
    );
    assert!(res_core.ok);
    let json_text = core_value_to_json(res_core.after_state.as_ref().unwrap()).unwrap();
    assert_eq!(json_text, r#"{"counter":18446744073709551618}"#);

    // ...while apply_as::<HostCounter> fails host i64 decode with E5008.
    let above_i64: BigInt = "18446744073709551617".parse().unwrap();
    let res_i64_err = compiled.apply_as::<HostCounter>(
        core_obj(vec![("counter", CoreValue::Int(above_i64))]),
        core_obj(vec![("delta", CoreValue::Int(BigInt::from(1)))]),
        None,
    );
    assert!(!res_i64_err.ok);
    assert!(
        res_i64_err
            .errors
            .iter()
            .any(|iss| iss.code.as_deref() == Some("E5008")),
        "expected E5008, got {:?}",
        res_i64_err.errors
    );
}

#[test]
fn ref_path_resolution_inside_transition_state() {
    #[derive(Debug, PartialEq)]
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
            let mut next_path = path.to_vec();
            next_path.push(PathSeg::Key("label".into()));
            let label = es
                .iter()
                .find(|(k, _)| k == "label")
                .map(|(_, v)| String::from_core_value_at(v, &next_path))
                .transpose()?
                .unwrap_or_default();
            Ok(Self { label })
        }
    }

    let mut node_props = IndexMap::new();
    node_props.insert("label".into(), Type::string(StringOptions::default()));
    let node_ty = Type::object(
        node_props,
        ObjectOptions {
            name: Some("Node".into()),
            ..Default::default()
        },
    );

    let mut state_props = IndexMap::new();
    state_props.insert(
        "nodes".into(),
        Type::map(
            &Type::string(StringOptions::default()),
            &node_ty,
            BaseOptions::default(),
        ),
    );
    state_props.insert(
        "primary".into(),
        Type::ref_to(&node_ty, BaseOptions::default()),
    );
    let state_ty = Type::object(
        state_props,
        ObjectOptions {
            name: Some("Cluster".into()),
            ..Default::default()
        },
    );

    let mut ev_props = IndexMap::new();
    ev_props.insert(
        "next_primary".into(),
        Type::string(StringOptions::default()),
    );
    let ev_ty = Type::object(
        ev_props,
        ObjectOptions {
            name: Some("Promote".into()),
            ..Default::default()
        },
    );

    let mut spec = TransitionDefineSpec::new("ClusterRef", state_ty.clone());
    spec.types.insert("Node".into(), node_ty);
    spec.types.insert("Cluster".into(), state_ty);
    spec.types.insert("Promote".into(), ev_ty.clone());
    spec.transitions.insert(
        "promote".into(),
        Transition::fn_def(
            None,
            None,
            Some(&ev_ty),
            |_| Vec::new(),
            |s| {
                expr::obj(vec![
                    expr::kv("nodes", s.before.prop("nodes")),
                    expr::kv("primary", s.event.prop("next_primary")),
                ])
            },
            |_| Vec::new(),
        ),
    );
    let compiled = Transition::define(spec).expect("compile ClusterRef");

    let before = core_obj(vec![
        (
            "nodes",
            core_obj(vec![
                (
                    "n1",
                    core_obj(vec![("label", CoreValue::Str("west".into()))]),
                ),
                (
                    "n2",
                    core_obj(vec![("label", CoreValue::Str("east".into()))]),
                ),
            ]),
        ),
        ("primary", CoreValue::Str(r#"$.nodes["n1"]"#.into())),
    ]);
    let event = core_obj(vec![(
        "next_primary",
        CoreValue::Str(r#"$.nodes["n2"]"#.into()),
    )]);
    let res = compiled.apply(before, event, None);
    assert!(res.ok, "issues: {:?}", res.issues);

    let after = res.after_state.expect("after_state");
    let CoreValue::Object(ref entries) = after else {
        panic!("expected object after_state");
    };
    let primary_ref = entries
        .iter()
        .find(|(k, _)| k == "primary")
        .map(|(_, v)| RefPath::<NodeHost>::from_core_value(v).unwrap())
        .unwrap();
    let target = resolve_ref::<NodeHost>(&after, primary_ref.as_str()).unwrap();
    assert_eq!(
        target,
        NodeHost {
            label: "east".into()
        }
    );
}

#[cfg(feature = "serde")]
#[test]
fn serde_integration_and_u64_max_e5008() {
    let compiled = build_bigint_counter_contract();

    let v_state = serde_json::json!({ "counter": 100 });
    let val_res = compiled.validate_state_serde(&v_state, None);
    assert!(val_res.ok);
    assert_eq!(val_res.value, Some(v_state.clone()));

    let h = compiled.state_hash_serde(&v_state).unwrap();
    assert_eq!(h.len(), 64);

    let v_ev = serde_json::json!({ "delta": 23 });
    let apply_ok = compiled.apply_serde(&v_state, &v_ev, None);
    assert!(apply_ok.ok);
    assert_eq!(
        apply_ok.after_state,
        Some(serde_json::json!({ "counter": 123 }))
    );

    let check_ok = compiled.check_serde(
        &v_state,
        &v_ev,
        &serde_json::json!({ "counter": 123 }),
        None,
    );
    assert!(check_ok.ok);

    // Pushing past u64::MAX during compute triggers E5008 when serializing to serde_json::Value.
    let v_max = serde_json::json!({ "counter": u64::MAX });
    let apply_overflow = compiled.apply_serde(&v_max, &serde_json::json!({ "delta": 2 }), None);
    assert!(!apply_overflow.ok);
    assert!(
        apply_overflow
            .errors
            .iter()
            .any(|iss| iss.code.as_deref() == Some("E5008")),
        "expected E5008 on >u64::MAX serde conversion, got {:?}",
        apply_overflow.errors
    );
}

#[test]
fn fifty_entity_strictly_increasing_incremental_matches_full() {
    let compiled = common::transition_corpus::build_strict_invariants_contract();
    let mut before_nodes = Vec::with_capacity(50);
    let mut after_ok_nodes = Vec::with_capacity(50);
    let mut after_bad_nodes = Vec::with_capacity(50);
    for i in 0..50usize {
        let id = format!("n{i:02}");
        let base_node = core_obj(vec![
            ("id", CoreValue::Str(id.clone())),
            ("seq", CoreValue::Int(BigInt::from(i as i64))),
            ("gen", CoreValue::Int(BigInt::from(1))),
            ("active", CoreValue::Bool(true)),
        ]);
        before_nodes.push(base_node);
        let ok_node = core_obj(vec![
            ("id", CoreValue::Str(id)),
            ("seq", CoreValue::Int(BigInt::from(i as i64))),
            ("gen", CoreValue::Int(BigInt::from(2))),
            ("active", CoreValue::Bool(true)),
        ]);
        after_ok_nodes.push(ok_node.clone());
        after_bad_nodes.push(ok_node);
    }

    let before = core_obj(vec![
        ("nodes", CoreValue::Array(before_nodes)),
        ("edges", CoreValue::Array(Vec::new())),
        ("max_nodes", CoreValue::Int(BigInt::from(100))),
    ]);
    let after_ok = core_obj(vec![
        ("nodes", CoreValue::Array(after_ok_nodes)),
        ("edges", CoreValue::Array(Vec::new())),
        ("max_nodes", CoreValue::Int(BigInt::from(100))),
    ]);

    let inc_ok = compiled.check_invariants(
        before.clone(),
        after_ok.clone(),
        Some(&CheckInvariantsOptions {
            incremental: Some(true),
        }),
    );
    let full_ok = compiled.check_invariants(
        before.clone(),
        after_ok,
        Some(&CheckInvariantsOptions {
            incremental: Some(false),
        }),
    );
    assert!(inc_ok.ok, "issues: {:?}", inc_ok.issues);
    assert_eq!(inc_ok.ok, full_ok.ok);
    assert_eq!(inc_ok.after_hash, full_ok.after_hash);
    assert_eq!(inc_ok.issues, full_ok.issues);

    // Mutate node 25 seq without increasing gen: triggers strictly_increasing on both modes.
    after_bad_nodes[25] = core_obj(vec![
        ("id", CoreValue::Str("n25".into())),
        ("seq", CoreValue::Int(BigInt::from(999))),
        ("gen", CoreValue::Int(BigInt::from(1))),
        ("active", CoreValue::Bool(true)),
    ]);
    let after_bad_mod = core_obj(vec![
        ("nodes", CoreValue::Array(after_bad_nodes)),
        ("edges", CoreValue::Array(Vec::new())),
        ("max_nodes", CoreValue::Int(BigInt::from(100))),
    ]);

    let inc_bad = compiled.check_invariants(
        before.clone(),
        after_bad_mod.clone(),
        Some(&CheckInvariantsOptions {
            incremental: Some(true),
        }),
    );
    let full_bad = compiled.check_invariants(
        before,
        after_bad_mod,
        Some(&CheckInvariantsOptions {
            incremental: Some(false),
        }),
    );
    assert!(!inc_bad.ok);
    assert_eq!(inc_bad.ok, full_bad.ok);
    assert_eq!(inc_bad.issues, full_bad.issues);
}

#[test]
fn pure_adapters_reducer_safe_reducer_guard_and_updater() {
    let compiled = common::transition_corpus::build_topology_transition_contract();
    let state = core_obj(vec![
        (
            "services",
            CoreValue::Array(vec![core_obj(vec![
                ("id", CoreValue::Str("gw".into())),
                ("host", CoreValue::Str("10.0.0.1".into())),
                ("port", CoreValue::Int(BigInt::from(8080))),
                ("replicas", CoreValue::Int(BigInt::from(2))),
                ("revision", CoreValue::Int(BigInt::from(1))),
            ])]),
        ),
        ("links", CoreValue::Array(vec![])),
    ]);
    let valid_ev = core_obj(vec![
        ("type", CoreValue::Str("scale_service".into())),
        ("service_id", CoreValue::Str("gw".into())),
        ("replicas", CoreValue::Int(BigInt::from(4))),
    ]);
    let bad_ev = core_obj(vec![
        ("type", CoreValue::Str("scale_service".into())),
        ("service_id", CoreValue::Str("missing".into())),
        ("replicas", CoreValue::Int(BigInt::from(4))),
    ]);

    let guard = compiled.to_guard(None);
    assert!(guard(state.clone(), valid_ev.clone()));
    assert!(!guard(state.clone(), bad_ev.clone()));

    let reducer = compiled.to_reducer(Some("scale_service".into()));
    let next = reducer(state.clone(), valid_ev.clone()).expect("reducer succeeds");
    let err = reducer(state.clone(), bad_ev.clone()).expect_err("reducer fails on bad event");
    assert!(!err.issues.is_empty());

    let safe_reducer = compiled.to_safe_reducer(None);
    let safe_ok = safe_reducer(state.clone(), valid_ev.clone());
    assert!(safe_ok.ok, "issues: {:?}", safe_ok.issues);
    assert_eq!(safe_ok.after_state, Some(next));
    let safe_bad = safe_reducer(state.clone(), bad_ev);
    assert!(!safe_bad.ok);

    let wrapped = compiled.wrap_updater(
        |before, _ev| {
            let mut next = before.clone();
            if let CoreValue::Object(ref mut es) = next {
                for (k, v) in es.iter_mut() {
                    if k == "services" {
                        if let CoreValue::Array(ref mut arr) = v {
                            if let Some(CoreValue::Object(ref mut s_es)) = arr.get_mut(0) {
                                for (sk, sv) in s_es.iter_mut() {
                                    if sk == "replicas" {
                                        *sv = CoreValue::Int(BigInt::from(4));
                                    } else if sk == "revision" {
                                        *sv = CoreValue::Int(BigInt::from(2));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            next
        },
        Some("scale_service".into()),
    );
    let wrapped_ok = wrapped(state.clone(), Some(valid_ev)).expect("wrapped updater succeeds");
    assert!(
        compiled
            .apply(
                state.clone(),
                core_obj(vec![
                    ("type", CoreValue::Str("scale_service".into())),
                    ("service_id", CoreValue::Str("gw".into())),
                    ("replicas", CoreValue::Int(BigInt::from(4))),
                ]),
                Some(&ApplyTransitionOptions {
                    transition: None,
                    incremental: Some(true),
                }),
            )
            .after_state
            == Some(wrapped_ok)
    );

    let wrapped_invariants_only = compiled.wrap_updater(
        |before, _ev| {
            let mut next = before.clone();
            if let CoreValue::Object(ref mut es) = next {
                for (k, v) in es.iter_mut() {
                    if k == "services" {
                        if let CoreValue::Array(ref mut arr) = v {
                            if let Some(CoreValue::Object(ref mut s_es)) = arr.get_mut(0) {
                                for (sk, sv) in s_es.iter_mut() {
                                    if sk == "revision" {
                                        *sv = CoreValue::Int(BigInt::from(2));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            next
        },
        None,
    );
    let bumped = wrapped_invariants_only(state.clone(), None).expect("bumped revision passes");

    let bad_updater = compiled.wrap_updater(
        |before, _ev| {
            let mut bad = before.clone();
            if let CoreValue::Object(ref mut es) = bad {
                for (k, v) in es.iter_mut() {
                    if k == "services" {
                        if let CoreValue::Array(ref mut arr) = v {
                            if let Some(CoreValue::Object(ref mut s_es)) = arr.get_mut(0) {
                                for (sk, sv) in s_es.iter_mut() {
                                    if sk == "revision" {
                                        // Decrementing monotonic revision from 2 -> 1 triggers invariant failure.
                                        *sv = CoreValue::Int(BigInt::from(1));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            bad
        },
        None,
    );
    assert!(bad_updater(bumped, None).is_err());

    let direct_check = compiled.check(
        core_obj(vec![
            ("services", CoreValue::Array(Vec::new())),
            ("links", CoreValue::Array(Vec::new())),
        ]),
        core_obj(vec![
            ("type", CoreValue::Str("scale_service".into())),
            ("service_id", CoreValue::Str("missing".into())),
            ("replicas", CoreValue::Int(BigInt::from(2))),
        ]),
        core_obj(vec![
            ("services", CoreValue::Array(Vec::new())),
            ("links", CoreValue::Array(Vec::new())),
        ]),
        Some(&CheckTransitionOptions {
            transition: Some("scale_service".into()),
            incremental: Some(true),
            enforce_deterministic_match: Some(false),
        }),
    );
    assert!(!direct_check.ok);
}

#[test]
fn transition_module_has_zero_parser_imports() {
    let src = std::fs::read_to_string(repo_root().join("decl-rs/src/transition.rs"))
        .expect("read decl-rs/src/transition.rs");
    for (idx, line) in src.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") {
            continue;
        }
        assert!(
            !trimmed.contains("crate::parse") && !trimmed.contains("tree_sitter"),
            "forbidden parser reference in decl-rs/src/transition.rs:{}: {}",
            idx + 1,
            trimmed
        );
    }
}
