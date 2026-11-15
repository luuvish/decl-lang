//! Rust corpus driver for `tests/transition/cases.json` matching TS `transition-corpus.ts`.

use std::path::PathBuf;

use decl_lang::core::{
    assert_rule, core_value_to_json, ctx, diagnostic, expr, json_to_core_value, std_fn, tpl,
    ApplyTransitionOptions, BaseOptions, CheckConcurrentMergeOptions, CheckInvariantsOptions,
    CheckTraceOptions, CheckTransitionOptions, CompClauseSpec, CompiledTransition, CoreValue,
    DerivedSpec, DiagnosticParamSpec, FrameDefaultPolicy, FrameSpec, IdentityScope, IntOptions,
    IrSeverity, MatchTypeTarget, MergePolicy, MonotonicDirection, MutableEntitySpec, NumberOptions,
    ObjectOptions, ObjectRules, SimulateTraceOptions, StringOptions, TemplateFragment,
    TraceStepInput, Transition, TransitionDefineSpec, TransitionIssue, TransitionSpec, Type,
};
use decl_lang::semantics::{js_num_str, json_str, read_json, Value};
use indexmap::IndexMap;
use num_bigint::BigInt;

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

fn v_bool(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        _ => panic!("expected JSON bool"),
    }
}

fn decode_state_input(case: &Value, obj_key: &str, json_key: &str) -> CoreValue {
    if let Some(Value::Str(raw_json)) = v_get(case, json_key) {
        return json_to_core_value(raw_json).expect("valid raw json fixture");
    }
    let obj_val = v_get(case, obj_key).unwrap_or_else(|| panic!("missing {obj_key}/{json_key}"));
    value_to_core_value(obj_val)
}

fn summarize_issue(i: &TransitionIssue) -> JVal {
    let mut fields = vec![("phase".into(), JVal::Str(i.phase.as_str().into()))];
    if let Some(code) = &i.code {
        fields.push(("code".into(), JVal::Str(code.clone())));
    }
    if let Some(id) = &i.id {
        fields.push(("id".into(), JVal::Str(id.clone())));
    }
    fields.push(("severity".into(), JVal::Str(i.severity.as_str().into())));
    fields.push(("message".into(), JVal::Str(i.message.clone())));
    fields.push(("path".into(), JVal::Str(i.path.clone())));
    fields.push(("decl_path".into(), JVal::Str(i.decl_path.clone())));
    if let Some(bp) = &i.before_path {
        fields.push(("before_path".into(), JVal::Str(bp.clone())));
    }
    if let Some(ap) = &i.after_path {
        fields.push(("after_path".into(), JVal::Str(ap.clone())));
    }
    if let Some(ep) = &i.event_path {
        fields.push(("event_path".into(), JVal::Str(ep.clone())));
    }
    if let Some(ent) = &i.entity {
        fields.push((
            "entity".into(),
            JVal::Obj(vec![
                ("type".into(), JVal::Str(ent.entity_type.clone())),
                ("key".into(), JVal::Str(ent.key.clone())),
            ]),
        ));
    }
    JVal::Obj(fields)
}

fn summarize_issues(issues: &[TransitionIssue]) -> JVal {
    JVal::Arr(issues.iter().map(summarize_issue).collect())
}

fn load_compiled_from_file(rel_path: &str) -> CompiledTransition {
    let raw = std::fs::read_to_string(rel_path).expect("read envelope file");
    let parsed = decl_lang::core::parse_transition_ir(&raw, None);
    assert!(parsed.ok, "failed to parse {rel_path}");
    decl_lang::core::compile_transition(parsed.envelope.as_ref().expect("envelope"), None)
        .expect("compile_transition failed")
}

fn is_hex_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn opt_str(opts: Option<&Value>, k1: &str, k2: Option<&str>) -> Option<String> {
    let o = opts?;
    v_get(o, k1)
        .or_else(|| k2.and_then(|alt| v_get(o, alt)))
        .and_then(|v| match v {
            Value::Str(s) => Some(s.to_string()),
            _ => None,
        })
}

fn opt_bool(opts: Option<&Value>, k1: &str, k2: Option<&str>) -> Option<bool> {
    let o = opts?;
    v_get(o, k1)
        .or_else(|| k2.and_then(|alt| v_get(o, alt)))
        .and_then(|v| match v {
            Value::Bool(b) => Some(*b),
            _ => None,
        })
}

fn opt_usize(opts: Option<&Value>, k1: &str, k2: Option<&str>) -> Option<usize> {
    let o = opts?;
    v_get(o, k1)
        .or_else(|| k2.and_then(|alt| v_get(o, alt)))
        .and_then(|v| match v {
            Value::Int(n) => usize::try_from(&n.to_big()).ok(),
            _ => None,
        })
}

// ---------------- DSL Contract Builders (matching transition-corpus.ts) ----------------

fn props_map<const N: usize>(
    items: [(&str, decl_lang::core::SchemaType); N],
) -> IndexMap<String, decl_lang::core::SchemaType> {
    let mut map = IndexMap::new();
    for (k, v) in items {
        map.insert(k.to_string(), v);
    }
    map
}

fn derived_map<const N: usize>(
    items: [(
        &str,
        (&decl_lang::core::SchemaType, decl_lang::core::SchemaExpr),
    ); N],
) -> IndexMap<String, DerivedSpec> {
    let mut map = IndexMap::new();
    for (k, (t, e)) in items {
        map.insert(k.to_string(), DerivedSpec::Typed(t.clone(), e));
    }
    map
}

/// Build the Rust `Transition::define` equivalent of `tests/transition/topology.transition.json`.
pub fn build_topology_transition_contract() -> CompiledTransition {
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
    let high_replicas_for_svc = high_replicas.clone();
    let t_str = Type::string(StringOptions::default());
    let t_int = Type::integer(IntOptions::default());

    let service = Type::object_with(
        props_map([
            ("id", Type::string(StringOptions::default())),
            ("host", Type::string(StringOptions::default())),
            ("port", port.clone()),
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
            (
                "revision",
                Type::defaulted(
                    &Type::integer(IntOptions {
                        minimum: Some(BigInt::from(1)),
                        ..Default::default()
                    }),
                    1i64,
                    BaseOptions::default(),
                ),
            ),
            (
                "quota_bytes",
                Type::defaulted(
                    &Type::bigint(IntOptions::default()),
                    0i64,
                    BaseOptions::default(),
                ),
            ),
            (
                "load_factor",
                Type::defaulted(
                    &Type::number(NumberOptions::default()),
                    1.0f64,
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
                ]),
                asserts: vec![assert_rule(
                    "scaled",
                    s.field("replicas").le(16),
                    Some(high_replicas_for_svc.call(vec![s.field("replicas")])),
                )],
                ..Default::default()
            }
        },
        ObjectOptions {
            name: Some("Service".into()),
            ..Default::default()
        },
    );

    let link = Type::object(
        props_map([
            ("id", Type::string(StringOptions::default())),
            ("source", Type::ref_to(&service, BaseOptions::default())),
            ("target", Type::ref_to(&service, BaseOptions::default())),
        ]),
        ObjectOptions {
            name: Some("Link".into()),
            ..Default::default()
        },
    );

    let topology = Type::object(
        props_map([
            ("services", Type::array(&service, Default::default())),
            ("links", Type::array(&link, Default::default())),
        ]),
        ObjectOptions {
            name: Some("Topology".into()),
            ..Default::default()
        },
    );

    let service_input = Type::object(
        props_map([
            ("id", Type::string(StringOptions::default())),
            ("host", Type::string(StringOptions::default())),
            ("port", port.clone()),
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
            (
                "revision",
                Type::defaulted(
                    &Type::integer(IntOptions {
                        minimum: Some(BigInt::from(1)),
                        ..Default::default()
                    }),
                    1i64,
                    BaseOptions::default(),
                ),
            ),
            (
                "quota_bytes",
                Type::defaulted(
                    &Type::bigint(IntOptions::default()),
                    0i64,
                    BaseOptions::default(),
                ),
            ),
            (
                "load_factor",
                Type::defaulted(
                    &Type::number(NumberOptions::default()),
                    1.0f64,
                    BaseOptions::default(),
                ),
            ),
        ]),
        ObjectOptions {
            name: Some("ServiceInput".into()),
            ..Default::default()
        },
    );

    let link_input = Type::object(
        props_map([
            ("id", Type::string(StringOptions::default())),
            ("source", Type::string(StringOptions::default())),
            ("target", Type::string(StringOptions::default())),
        ]),
        ObjectOptions {
            name: Some("LinkInput".into()),
            ..Default::default()
        },
    );

    let add_service_event = Type::object(
        props_map([
            ("type", Type::literal("add_service", BaseOptions::default())),
            ("service", service_input.clone()),
        ]),
        ObjectOptions {
            name: Some("AddServiceEvent".into()),
            ..Default::default()
        },
    );

    let add_link_event = Type::object(
        props_map([
            ("type", Type::literal("add_link", BaseOptions::default())),
            ("link", link_input.clone()),
        ]),
        ObjectOptions {
            name: Some("AddLinkEvent".into()),
            ..Default::default()
        },
    );

    let scale_service_event = Type::object(
        props_map([
            (
                "type",
                Type::literal("scale_service", BaseOptions::default()),
            ),
            ("service_id", Type::string(StringOptions::default())),
            ("replicas", Type::integer(IntOptions::default())),
        ]),
        ObjectOptions {
            name: Some("ScaleServiceEvent".into()),
            ..Default::default()
        },
    );

    let rebalance_replicas_event = Type::object(
        props_map([
            (
                "type",
                Type::literal("rebalance_replicas", BaseOptions::default()),
            ),
            (
                "targets",
                Type::array(&Type::string(StringOptions::default()), Default::default()),
            ),
        ]),
        ObjectOptions {
            name: Some("RebalanceReplicasEvent".into()),
            ..Default::default()
        },
    );

    let topology_event = Type::union(
        vec![
            add_service_event.clone(),
            add_link_event.clone(),
            scale_service_event.clone(),
            rebalance_replicas_event.clone(),
        ],
        BaseOptions {
            name: Some("TopologyEvent".into()),
            ..Default::default()
        },
    );

    let mut spec = TransitionDefineSpec::new("TopologyTransitions", topology.clone());
    spec.event = Some(topology_event.clone());
    for (nm, sc) in [
        ("Port", port),
        ("Service", service.clone()),
        ("Link", link.clone()),
        ("Topology", topology),
        ("ServiceInput", service_input),
        ("LinkInput", link_input),
        ("TopologyEvent", topology_event),
    ] {
        spec.types.insert(nm.into(), sc);
    }
    spec.diagnostics.push(high_replicas);
    spec.identities = vec![
        Transition::identity(&service, ["id"], IdentityScope::Universe, None),
        Transition::identity(&link, ["id"], IdentityScope::Universe, None),
    ];
    spec.entity_invariants = vec![
        Transition::immutable(&service, ["id"], Some("stable_service_id"), None, None),
        Transition::immutable(
            &link,
            ["source", "target"],
            Some("stable_link_endpoints"),
            None,
            None,
        ),
        Transition::monotonic(
            &service,
            "revision",
            MonotonicDirection::NonDecreasing,
            Some("revision_non_decreasing"),
            None,
            None,
        ),
    ];

    let svc_target: MatchTypeTarget = service.clone().into();
    let lnk_target: MatchTypeTarget = link.clone().into();
    spec.transitions.insert(
        "add_service".into(),
        Transition::fn_def(
            Some("type"),
            Some("add_service".into()),
            Some(&add_service_event),
            |s| {
                vec![Transition::assert_rule(
                    "unique_service_id",
                    s.event
                        .prop("service")
                        .prop("id")
                        .is_in(s.before_entities.get("Service"))
                        .not(),
                    None,
                )]
            },
            |s| {
                s.before.with_patch(vec![(
                    "services".into(),
                    expr::arr([
                        expr::spread(s.before.prop("services")),
                        s.event.prop("service").into(),
                    ]),
                )])
            },
            |_| Vec::new(),
        ),
    );
    spec.transitions.insert(
        "add_link".into(),
        Transition::fn_def(
            Some("type"),
            Some("add_link".into()),
            Some(&add_link_event),
            |s| {
                vec![Transition::assert_rule(
                    "unique_link_id",
                    s.event
                        .prop("link")
                        .prop("id")
                        .is_in(s.before_entities.get("Link"))
                        .not(),
                    None,
                )]
            },
            |s| {
                s.before.with_patch(vec![(
                    "links".into(),
                    expr::arr([
                        expr::spread(s.before.prop("links")),
                        s.event.prop("link").into(),
                    ]),
                )])
            },
            |_| Vec::new(),
        ),
    );
    spec.transitions.insert(
        "scale_service".into(),
        Transition::fn_def(
            Some("type"),
            Some("scale_service".into()),
            Some(&scale_service_event),
            |s| {
                vec![
                    Transition::assert_rule(
                        "service_exists",
                        s.event
                            .prop("service_id")
                            .is_in(s.before_entities.get("Service")),
                        None,
                    ),
                    Transition::assert_rule(
                        "positive_replicas",
                        s.event.prop("replicas").ge(1),
                        None,
                    ),
                ]
            },
            |s| {
                let comp = expr::comp(
                    vec![CompClauseSpec {
                        iter: s.before.prop("services"),
                        as_name: Some("s".into()),
                        where_pred: None,
                    }],
                    |vars| {
                        let sv = &vars[0];
                        expr::if_else(
                            sv.prop("id").eq(s.event.prop("service_id")),
                            sv.with_patch(vec![
                                ("replicas".into(), s.event.prop("replicas")),
                                ("revision".into(), sv.prop("revision").add(1)),
                            ]),
                            sv.clone(),
                        )
                    },
                );
                s.before.with_patch(vec![("services".into(), comp)])
            },
            |_| Vec::new(),
        ),
    );
    spec.transitions.insert(
        "rebalance_replicas".into(),
        Transition::relation(
            Some("type"),
            Some("rebalance_replicas".into()),
            Some(&rebalance_replicas_event),
            |s| {
                vec![Transition::assert_rule(
                    "at_least_two_targets",
                    std_fn::array::count(s.event.prop("targets")).ge(2),
                    None,
                )]
            },
            |s| FrameSpec {
                default_policy: FrameDefaultPolicy::PreserveUnmentioned,
                mutable_entities: vec![MutableEntitySpec {
                    entity: Some(svc_target.clone()),
                    keys_expr: Some(s.event.prop("targets")),
                    fields: Some(vec!["replicas".into(), "revision".into()]),
                }],
                allow_add: Vec::new(),
                forbid_add: vec![svc_target.clone(), lnk_target.clone()],
                allow_remove: Vec::new(),
                forbid_remove: vec![svc_target, lnk_target],
            },
            |s| {
                let after_sum = std_fn::array::sum(expr::comp(
                    vec![CompClauseSpec {
                        iter: s.after.prop("services"),
                        as_name: Some("s".into()),
                        where_pred: None,
                    }],
                    |vars| vars[0].prop("replicas"),
                ));
                let before_sum = std_fn::array::sum(expr::comp(
                    vec![CompClauseSpec {
                        iter: s.before.prop("services"),
                        as_name: Some("s".into()),
                        where_pred: None,
                    }],
                    |vars| vars[0].prop("replicas"),
                ));
                vec![Transition::assert_rule(
                    "conserve_total_replicas",
                    after_sum.eq(before_sum),
                    None,
                )]
            },
        ),
    );
    let _: IndexMap<String, TransitionSpec> = spec.transitions.clone();
    Transition::define(spec).expect("build_topology_transition_contract failed")
}

/// Build the Rust `Transition::define` equivalent of `tests/transition/router_ports.transition.json`.
pub fn build_router_ports_contract() -> CompiledTransition {
    let port_item = Type::object(
        props_map([
            ("name", Type::string(StringOptions::default())),
            (
                "speed_gbps",
                Type::integer(IntOptions {
                    minimum: Some(BigInt::from(1)),
                    ..Default::default()
                }),
            ),
        ]),
        ObjectOptions {
            name: Some("PortItem".into()),
            ..Default::default()
        },
    );
    let router = Type::object(
        props_map([
            ("id", Type::string(StringOptions::default())),
            ("ports", Type::array(&port_item, Default::default())),
        ]),
        ObjectOptions {
            name: Some("Router".into()),
            ..Default::default()
        },
    );
    let network_state = Type::object(
        props_map([("routers", Type::array(&router, Default::default()))]),
        ObjectOptions {
            name: Some("NetworkState".into()),
            ..Default::default()
        },
    );
    let mut spec = TransitionDefineSpec::new("RouterPorts", network_state.clone());
    spec.types.insert("PortItem".into(), port_item.clone());
    spec.types.insert("Router".into(), router.clone());
    spec.types.insert("NetworkState".into(), network_state);
    spec.identities = vec![
        Transition::identity(&router, ["id"], IdentityScope::Universe, None),
        Transition::identity(&port_item, ["name"], IdentityScope::Parent, None),
    ];
    Transition::define(spec).expect("build_router_ports_contract failed")
}

/// Build the Rust `Transition::define` equivalent of `tests/transition/invariants_strict.transition.json`.
pub fn build_strict_invariants_contract() -> CompiledTransition {
    let edge_ref = Type::ref_type("Edge", None, BaseOptions::default());
    let edge_ref_for_rule = edge_ref.clone();
    let t_int = Type::integer(IntOptions::default());
    let node = Type::object_with(
        props_map([
            ("id", Type::string(StringOptions::default())),
            (
                "seq",
                Type::integer(IntOptions {
                    minimum: Some(BigInt::from(0)),
                    ..Default::default()
                }),
            ),
            (
                "gen",
                Type::integer(IntOptions {
                    minimum: Some(BigInt::from(0)),
                    ..Default::default()
                }),
            ),
            ("active", Type::boolean(BaseOptions::default())),
        ]),
        move |_| ObjectRules {
            derived: derived_map([(
                "inbound_count",
                (
                    &t_int,
                    std_fn::array::count(ctx::referrers(edge_ref_for_rule.clone(), "target")),
                ),
            )]),
            ..Default::default()
        },
        ObjectOptions {
            name: Some("Node".into()),
            ..Default::default()
        },
    );
    let edge = Type::object(
        props_map([
            ("id", Type::string(StringOptions::default())),
            ("source", Type::ref_to(&node, BaseOptions::default())),
            ("target", Type::ref_to(&node, BaseOptions::default())),
        ]),
        ObjectOptions {
            name: Some("Edge".into()),
            ..Default::default()
        },
    );
    let graph_state = Type::object(
        props_map([
            ("nodes", Type::array(&node, Default::default())),
            ("edges", Type::array(&edge, Default::default())),
            (
                "max_nodes",
                Type::defaulted(
                    &Type::integer(IntOptions {
                        minimum: Some(BigInt::from(1)),
                        ..Default::default()
                    }),
                    10i64,
                    BaseOptions::default(),
                ),
            ),
        ]),
        ObjectOptions {
            name: Some("GraphState".into()),
            ..Default::default()
        },
    );

    let mut spec = TransitionDefineSpec::new("StrictInvariants", graph_state.clone());
    spec.types.insert("Node".into(), node.clone());
    spec.types.insert("Edge".into(), edge.clone());
    spec.types.insert("GraphState".into(), graph_state);
    spec.identities = vec![
        Transition::identity(&node, ["id"], IdentityScope::Universe, None),
        Transition::identity(&edge, ["id"], IdentityScope::Universe, None),
    ];
    spec.entity_invariants = vec![
        Transition::immutable(&node, ["id"], Some("stable_node_id"), None, None),
        Transition::monotonic(
            &node,
            "gen",
            MonotonicDirection::StrictlyIncreasing,
            Some("strict_gen"),
            None,
            None,
        ),
        Transition::monotonic(
            &node,
            "seq",
            MonotonicDirection::NonDecreasing,
            Some("nondec_seq"),
            None,
            None,
        ),
        Transition::on_added(&node, Some("node_added_gen"), |s| {
            vec![Transition::assert_rule(
                "initial_gen_positive",
                s.after_entity.prop("gen").ge(1),
                None,
            )]
        }),
        Transition::on_removed(&node, Some("node_remove_inactive"), |s| {
            vec![Transition::assert_rule(
                "cannot_remove_active",
                s.before_entity.prop("active").not(),
                None,
            )]
        }),
        Transition::on_matched(&node, Some("node_matched_rules"), |s| {
            vec![
                Transition::when(
                    s.moved.clone(),
                    [Transition::assert_rule(
                        "active_on_move",
                        s.after_entity.prop("active"),
                        None,
                    )],
                ),
                Transition::assert_rule(
                    "active_keeps_inbound",
                    s.after_entity.prop("active").not().or(s
                        .after_entity
                        .prop("inbound_count")
                        .ge(s.before_entity.prop("inbound_count"))),
                    None,
                ),
            ]
        }),
    ];
    let after = decl_lang::core::TransitionExprScope::default().after;
    spec.state_invariants = vec![Transition::assert_rule(
        "node_count_limit",
        std_fn::array::count(after.prop("nodes")).le(after.prop("max_nodes")),
        None,
    )];
    Transition::define(spec).expect("build_strict_invariants_contract failed")
}

// ---------------- Corpus Case Runners ----------------

fn run_ir_roundtrip(name: &str, c: &Value) -> JVal {
    let rel = v_str(v_get(c, "envelope_file").unwrap());
    let raw = std::fs::read_to_string(rel).unwrap();
    let parsed1 = decl_lang::core::parse_transition_ir(&raw, None);
    assert!(parsed1.ok, "parsed1 failed");
    let ser1 =
        decl_lang::core::serialize_transition_ir(parsed1.envelope.as_ref().unwrap()).unwrap();
    let parsed2 = decl_lang::core::parse_transition_ir(&ser1, None);
    assert!(parsed2.ok, "parsed2 failed");
    let ser2 =
        decl_lang::core::serialize_transition_ir(parsed2.envelope.as_ref().unwrap()).unwrap();
    let compiled = decl_lang::core::compile_transition(parsed2.envelope.as_ref().unwrap(), None)
        .expect("compile_transition failed");
    let insp = compiled.inspect();

    let mut samples_out = Vec::new();
    if let Some(Value::JArr(samples)) = v_get(c, "samples") {
        for s in samples.iter() {
            let label = v_str(v_get(s, "label").unwrap()).to_string();
            let a_json = v_str(v_get(s, "a_json").unwrap());
            let b_json = v_str(v_get(s, "b_json").unwrap());
            let expect_eq = v_bool(v_get(s, "expect_equal").unwrap());
            let ha =
                decl_lang::core::state_hash(json_to_core_value(a_json).unwrap(), Some(&compiled))
                    .unwrap();
            let hb =
                decl_lang::core::state_hash(json_to_core_value(b_json).unwrap(), Some(&compiled))
                    .unwrap();
            let equal = ha == hb;
            assert_eq!(equal, expect_eq, "stateHash mismatch for sample {label}");
            samples_out.push(JVal::Obj(vec![
                ("label".into(), JVal::Str(label)),
                ("equal".into(), JVal::Bool(equal)),
                ("matches_expectation".into(), JVal::Bool(equal == expect_eq)),
            ]));
        }
    }

    let validate_issues =
        decl_lang::core::validate_transition_ir(parsed2.envelope.as_ref().unwrap(), None).len();
    JVal::Obj(vec![
        ("name".into(), JVal::Str(name.into())),
        ("parse_ok".into(), JVal::Bool(parsed1.ok && parsed2.ok)),
        ("roundtrip_identical".into(), JVal::Bool(ser1 == ser2)),
        (
            "validate_issues".into(),
            JVal::IntNum(validate_issues.to_string()),
        ),
        (
            "transition_names".into(),
            JVal::Arr(insp.transition_names.into_iter().map(JVal::Str).collect()),
        ),
        (
            "identity_types".into(),
            JVal::Arr(
                insp.identities
                    .into_iter()
                    .map(|id| JVal::Str(id.entity_type))
                    .collect(),
            ),
        ),
        (
            "entity_invariant_count".into(),
            JVal::IntNum(insp.entity_invariants.len().to_string()),
        ),
        (
            "state_portable".into(),
            JVal::Bool(insp.state_summary.portable),
        ),
        ("samples".into(), JVal::Arr(samples_out)),
    ])
}

fn run_ir_fail_closed(name: &str, c: &Value) -> JVal {
    let mut results = Vec::new();
    let Some(Value::JArr(variants)) = v_get(c, "variants") else {
        panic!("missing variants in ir_fail_closed");
    };
    for v in variants.iter() {
        let label = v_str(v_get(v, "label").unwrap()).to_string();
        let raw = v_str(v_get(v, "raw").unwrap());
        let parsed = decl_lang::core::parse_transition_ir(raw, None);
        if !parsed.ok || parsed.envelope.is_none() {
            results.push(JVal::Obj(vec![
                ("label".into(), JVal::Str(label)),
                ("ok".into(), JVal::Bool(false)),
                ("stage".into(), JVal::Str("parse".into())),
                ("issues".into(), summarize_issues(&parsed.diagnostics)),
            ]));
            continue;
        }
        match decl_lang::core::compile_transition(parsed.envelope.as_ref().unwrap(), None) {
            Ok(_) => results.push(JVal::Obj(vec![
                ("label".into(), JVal::Str(label)),
                ("ok".into(), JVal::Bool(true)),
                ("stage".into(), JVal::Str("compile".into())),
                ("issues".into(), JVal::Arr(Vec::new())),
            ])),
            Err(err) => results.push(JVal::Obj(vec![
                ("label".into(), JVal::Str(label)),
                ("ok".into(), JVal::Bool(false)),
                ("stage".into(), JVal::Str("compile".into())),
                ("issues".into(), summarize_issues(&err.issues)),
            ])),
        }
    }
    JVal::Obj(vec![
        ("name".into(), JVal::Str(name.into())),
        ("variants".into(), JVal::Arr(results)),
    ])
}

fn run_diff(name: &str, c: &Value) -> JVal {
    let compiled = load_compiled_from_file(v_str(v_get(c, "envelope_file").unwrap()));
    let before = decode_state_input(c, "before", "before_json");
    let after = decode_state_input(c, "after", "after_json");
    let d = compiled.diff(before, after);

    let mut by_type_entries = Vec::new();
    for (t, g) in &d.by_type {
        let keys_arr = |items: &[decl_lang::core::EntityDiffItem]| {
            JVal::Arr(items.iter().map(|x| JVal::Str(x.key.clone())).collect())
        };
        by_type_entries.push((
            t.clone(),
            JVal::Obj(vec![
                ("added".into(), keys_arr(&g.added)),
                ("removed".into(), keys_arr(&g.removed)),
                ("moved".into(), keys_arr(&g.moved)),
                ("modified".into(), keys_arr(&g.modified)),
                ("unchanged".into(), keys_arr(&g.unchanged)),
            ]),
        ));
    }

    let mut changes_out = Vec::new();
    for ch in &d.changes {
        let mut fields = vec![
            ("type".into(), JVal::Str(ch.entity_type.clone())),
            ("key".into(), JVal::Str(ch.key.clone())),
            ("status".into(), JVal::Str(ch.status.as_str().into())),
            ("moved".into(), JVal::Bool(ch.moved)),
            ("modified".into(), JVal::Bool(ch.modified)),
        ];
        if let Some(bp) = &ch.before_path {
            fields.push(("before_path".into(), JVal::Str(bp.clone())));
        }
        if let Some(ap) = &ch.after_path {
            fields.push(("after_path".into(), JVal::Str(ap.clone())));
        }
        fields.push((
            "modified_fields".into(),
            JVal::Arr(ch.modified_fields.iter().cloned().map(JVal::Str).collect()),
        ));
        changes_out.push(JVal::Obj(fields));
    }

    JVal::Obj(vec![
        ("name".into(), JVal::Str(name.into())),
        ("ok".into(), JVal::Bool(d.ok)),
        ("stuttering".into(), JVal::Bool(d.stuttering)),
        ("has_changes".into(), JVal::Bool(d.has_changes)),
        (
            "same_hash".into(),
            JVal::Bool(d.before_hash == d.after_hash),
        ),
        ("by_type".into(), JVal::Obj(by_type_entries)),
        ("changes".into(), JVal::Arr(changes_out)),
        ("issues".into(), summarize_issues(&d.issues)),
    ])
}

fn run_validate_state(name: &str, c: &Value) -> JVal {
    let compiled = load_compiled_from_file(v_str(v_get(c, "envelope_file").unwrap()));
    let state = decode_state_input(c, "state", "state_json");
    let res = compiled.validate_state(state, None);
    let mut fields = vec![
        ("name".into(), JVal::Str(name.into())),
        ("ok".into(), JVal::Bool(res.ok)),
        ("portable".into(), JVal::Bool(res.portable)),
        (
            "has_hash".into(),
            JVal::Bool(res.hash.as_deref().is_some_and(is_hex_sha256)),
        ),
    ];
    if let Some(val) = &res.value {
        fields.push(("value".into(), JVal::from_core(val)));
    }
    fields.push(("issues".into(), summarize_issues(&res.issues)));
    JVal::Obj(fields)
}

fn diff_equal_jval(a: &JVal, b: &JVal) -> bool {
    a.to_pretty(0) == b.to_pretty(0)
}

fn summarize_transition_result_cmp<S>(res: &decl_lang::core::TransitionResult<S>) -> String
where
    S: PartialEq,
{
    let _ = res;
    String::new()
}

fn transition_result_jval(res: &decl_lang::core::TransitionResult<CoreValue>) -> JVal {
    let mut fields = vec![
        ("ok".into(), JVal::Bool(res.ok)),
        ("portable".into(), JVal::Bool(res.portable)),
        (
            "transition".into(),
            res.transition
                .as_ref()
                .map_or(JVal::Null, |t| JVal::Str(t.clone())),
        ),
        (
            "before_hash".into(),
            res.before_hash
                .as_ref()
                .map_or(JVal::Null, |h| JVal::Str(h.clone())),
        ),
        (
            "after_hash".into(),
            res.after_hash
                .as_ref()
                .map_or(JVal::Null, |h| JVal::Str(h.clone())),
        ),
        (
            "stuttering".into(),
            JVal::Bool(res.stuttering.unwrap_or(false)),
        ),
        (
            "before_state".into(),
            res.before_state
                .as_ref()
                .map_or(JVal::Null, JVal::from_core),
        ),
        (
            "after_state".into(),
            res.after_state.as_ref().map_or(JVal::Null, JVal::from_core),
        ),
        (
            "diff_has_changes".into(),
            res.diff
                .as_ref()
                .map_or(JVal::Null, |d| JVal::Bool(d.has_changes)),
        ),
        ("issues".into(), summarize_issues(&res.issues)),
    ];
    let _ = &mut fields;
    JVal::Obj(fields)
}

fn run_check_invariants(name: &str, c: &Value) -> JVal {
    let compiled = load_compiled_from_file(v_str(v_get(c, "envelope_file").unwrap()));
    let before = decode_state_input(c, "before", "before_json");
    let after = decode_state_input(c, "after", "after_json");
    let inc_res = compiled.check_invariants(
        before.clone(),
        after.clone(),
        Some(&CheckInvariantsOptions {
            incremental: Some(true),
        }),
    );
    let full_res = compiled.check_invariants(
        before,
        after,
        Some(&CheckInvariantsOptions {
            incremental: Some(false),
        }),
    );
    let _ = summarize_transition_result_cmp(&inc_res);
    assert!(
        diff_equal_jval(
            &transition_result_jval(&inc_res),
            &transition_result_jval(&full_res),
        ),
        "incremental vs full mismatch in check_invariants case {name}"
    );
    let same_hash = match (&inc_res.before_hash, &inc_res.after_hash) {
        (Some(bh), Some(ah)) => bh == ah,
        _ => false,
    };
    JVal::Obj(vec![
        ("name".into(), JVal::Str(name.into())),
        ("ok".into(), JVal::Bool(inc_res.ok)),
        ("incremental_matches_full".into(), JVal::Bool(true)),
        (
            "stuttering".into(),
            JVal::Bool(inc_res.stuttering.unwrap_or(false)),
        ),
        ("before_hash_eq_after_hash".into(), JVal::Bool(same_hash)),
        ("issues".into(), summarize_issues(&inc_res.issues)),
    ])
}

fn run_apply(name: &str, c: &Value) -> JVal {
    let compiled = load_compiled_from_file(v_str(v_get(c, "envelope_file").unwrap()));
    let before = decode_state_input(c, "before", "before_json");
    let event = value_to_core_value(v_get(c, "event").unwrap());
    let transition = opt_str(v_get(c, "options"), "transition", None);
    let inc_res = compiled.apply(
        before.clone(),
        event.clone(),
        Some(&ApplyTransitionOptions {
            transition: transition.clone(),
            incremental: Some(true),
        }),
    );
    let full_res = compiled.apply(
        before,
        event,
        Some(&ApplyTransitionOptions {
            transition,
            incremental: Some(false),
        }),
    );
    assert!(
        diff_equal_jval(
            &transition_result_jval(&inc_res),
            &transition_result_jval(&full_res),
        ),
        "incremental vs full mismatch in apply case {name}"
    );
    let mut fields = vec![
        ("name".into(), JVal::Str(name.into())),
        ("ok".into(), JVal::Bool(inc_res.ok)),
        ("portable".into(), JVal::Bool(inc_res.portable)),
    ];
    if let Some(tr) = &inc_res.transition {
        fields.push(("transition".into(), JVal::Str(tr.clone())));
    }
    fields.push((
        "stuttering".into(),
        JVal::Bool(inc_res.stuttering.unwrap_or(false)),
    ));
    fields.push(("incremental_matches_full".into(), JVal::Bool(true)));
    if let Some(st) = &inc_res.after_state {
        fields.push(("after_state".into(), JVal::from_core(st)));
        if inc_res.ok {
            let canon = compiled.to_canonical_state_core_value(st.clone());
            let raw_json = core_value_to_json(&canon).unwrap();
            fields.push(("after_state_json".into(), JVal::Str(raw_json)));
        }
    }
    if let Some(d) = &inc_res.diff {
        fields.push(("diff_has_changes".into(), JVal::Bool(d.has_changes)));
    }
    fields.push((
        "warnings_count".into(),
        JVal::IntNum(inc_res.warnings.len().to_string()),
    ));
    fields.push((
        "errors_count".into(),
        JVal::IntNum(inc_res.errors.len().to_string()),
    ));
    fields.push(("issues".into(), summarize_issues(&inc_res.issues)));
    JVal::Obj(fields)
}

fn run_check(name: &str, c: &Value) -> JVal {
    let compiled = load_compiled_from_file(v_str(v_get(c, "envelope_file").unwrap()));
    let before = decode_state_input(c, "before", "before_json");
    let after = decode_state_input(c, "after", "after_json");
    let event = value_to_core_value(v_get(c, "event").unwrap());
    let opts = v_get(c, "options");
    let transition = opt_str(opts, "transition", None);
    let enforce_det = opt_bool(
        opts,
        "enforceDeterministicMatch",
        Some("enforce_deterministic_match"),
    );
    let inc_res = compiled.check(
        before.clone(),
        event.clone(),
        after.clone(),
        Some(&CheckTransitionOptions {
            transition: transition.clone(),
            incremental: Some(true),
            enforce_deterministic_match: enforce_det,
        }),
    );
    let full_res = compiled.check(
        before,
        event,
        after,
        Some(&CheckTransitionOptions {
            transition,
            incremental: Some(false),
            enforce_deterministic_match: enforce_det,
        }),
    );
    assert!(
        diff_equal_jval(
            &transition_result_jval(&inc_res),
            &transition_result_jval(&full_res),
        ),
        "incremental vs full mismatch in check case {name}"
    );
    let mut fields = vec![
        ("name".into(), JVal::Str(name.into())),
        ("ok".into(), JVal::Bool(inc_res.ok)),
    ];
    if let Some(tr) = &inc_res.transition {
        fields.push(("transition".into(), JVal::Str(tr.clone())));
    }
    fields.push((
        "stuttering".into(),
        JVal::Bool(inc_res.stuttering.unwrap_or(false)),
    ));
    fields.push(("incremental_matches_full".into(), JVal::Bool(true)));
    if let Some(st) = &inc_res.after_state {
        fields.push(("after_state".into(), JVal::from_core(st)));
    }
    fields.push(("issues".into(), summarize_issues(&inc_res.issues)));
    JVal::Obj(fields)
}

fn decode_steps(c: &Value) -> Vec<TraceStepInput> {
    let Some(Value::JArr(steps)) = v_get(c, "steps") else {
        return Vec::new();
    };
    steps
        .iter()
        .map(|s| {
            if let Some(ev_v) = v_get(s, "event") {
                let ev = value_to_core_value(ev_v);
                let tr = v_get(s, "transition").and_then(|v| match v {
                    Value::Str(t) => Some(t.to_string()),
                    _ => None,
                });
                TraceStepInput {
                    event: ev,
                    transition: tr,
                }
            } else {
                TraceStepInput::event_only(value_to_core_value(s))
            }
        })
        .collect()
}

fn trace_result_jval(res: &decl_lang::core::TraceResult<CoreValue>) -> JVal {
    JVal::Obj(vec![
        ("ok".into(), JVal::Bool(res.ok)),
        (
            "states".into(),
            JVal::Arr(res.states.iter().map(JVal::from_core).collect()),
        ),
        (
            "hashes".into(),
            JVal::Arr(res.hashes.iter().cloned().map(JVal::Str).collect()),
        ),
        (
            "steps".into(),
            JVal::Arr(
                res.steps
                    .iter()
                    .map(|s| {
                        JVal::Obj(vec![
                            ("index".into(), JVal::IntNum(s.index.to_string())),
                            ("ok".into(), JVal::Bool(s.ok)),
                            (
                                "transition".into(),
                                s.transition
                                    .as_ref()
                                    .map_or(JVal::Null, |t| JVal::Str(t.clone())),
                            ),
                            (
                                "stuttering".into(),
                                JVal::Bool(s.stuttering.unwrap_or(false)),
                            ),
                            (
                                "state".into(),
                                s.state.as_ref().map_or(JVal::Null, JVal::from_core),
                            ),
                            ("issues".into(), summarize_issues(&s.issues)),
                        ])
                    })
                    .collect(),
            ),
        ),
        ("issues".into(), summarize_issues(&res.issues)),
    ])
}

fn run_simulate_trace(name: &str, c: &Value) -> JVal {
    let compiled = load_compiled_from_file(v_str(v_get(c, "envelope_file").unwrap()));
    let initial = value_to_core_value(v_get(c, "initial").unwrap());
    let steps = decode_steps(c);
    let opts = v_get(c, "options");
    let max_steps = opt_usize(opts, "maxSteps", Some("max_steps"));
    let stop_on_error = opt_bool(opts, "stopOnError", Some("stop_on_error"));
    let inc_res = compiled.simulate_trace(
        initial.clone(),
        steps.clone(),
        Some(&SimulateTraceOptions {
            max_steps,
            stop_on_error,
            incremental: Some(true),
        }),
    );
    let full_res = compiled.simulate_trace(
        initial,
        steps,
        Some(&SimulateTraceOptions {
            max_steps,
            stop_on_error,
            incremental: Some(false),
        }),
    );
    assert!(
        diff_equal_jval(&trace_result_jval(&inc_res), &trace_result_jval(&full_res)),
        "incremental vs full mismatch in simulate_trace case {name}"
    );
    let steps_ok = JVal::Arr(
        inc_res
            .steps
            .iter()
            .map(|s| {
                let mut f = vec![
                    ("index".into(), JVal::IntNum(s.index.to_string())),
                    ("ok".into(), JVal::Bool(s.ok)),
                ];
                if let Some(tr) = &s.transition {
                    f.push(("transition".into(), JVal::Str(tr.clone())));
                }
                f.push((
                    "stuttering".into(),
                    JVal::Bool(s.stuttering.unwrap_or(false)),
                ));
                JVal::Obj(f)
            })
            .collect(),
    );
    let mut fields = vec![
        ("name".into(), JVal::Str(name.into())),
        ("ok".into(), JVal::Bool(inc_res.ok)),
        (
            "states_count".into(),
            JVal::IntNum(inc_res.states.len().to_string()),
        ),
        (
            "hashes_count".into(),
            JVal::IntNum(inc_res.hashes.len().to_string()),
        ),
        ("steps_ok".into(), steps_ok),
    ];
    if let Some(fs) = &inc_res.final_state {
        fields.push(("final_state".into(), JVal::from_core(fs)));
    }
    fields.push(("issues".into(), summarize_issues(&inc_res.issues)));
    JVal::Obj(fields)
}

fn run_check_trace(name: &str, c: &Value) -> JVal {
    let compiled = load_compiled_from_file(v_str(v_get(c, "envelope_file").unwrap()));
    let states = match v_get(c, "states") {
        Some(Value::JArr(xs)) => xs.iter().map(value_to_core_value).collect(),
        _ => Vec::new(),
    };
    let steps = decode_steps(c);
    let opts = v_get(c, "options");
    let enforce_det = opt_bool(
        opts,
        "enforceDeterministicMatch",
        Some("enforce_deterministic_match"),
    );
    let inc_res = compiled.check_trace(
        states.clone(),
        steps.clone(),
        Some(&CheckTraceOptions {
            enforce_deterministic_match: enforce_det,
            incremental: Some(true),
        }),
    );
    let full_res = compiled.check_trace(
        states,
        steps,
        Some(&CheckTraceOptions {
            enforce_deterministic_match: enforce_det,
            incremental: Some(false),
        }),
    );
    assert!(
        diff_equal_jval(&trace_result_jval(&inc_res), &trace_result_jval(&full_res)),
        "incremental vs full mismatch in check_trace case {name}"
    );
    let steps_ok = JVal::Arr(
        inc_res
            .steps
            .iter()
            .map(|s| {
                let mut f = vec![
                    ("index".into(), JVal::IntNum(s.index.to_string())),
                    ("ok".into(), JVal::Bool(s.ok)),
                ];
                if let Some(tr) = &s.transition {
                    f.push(("transition".into(), JVal::Str(tr.clone())));
                }
                JVal::Obj(f)
            })
            .collect(),
    );
    JVal::Obj(vec![
        ("name".into(), JVal::Str(name.into())),
        ("ok".into(), JVal::Bool(inc_res.ok)),
        (
            "states_count".into(),
            JVal::IntNum(inc_res.states.len().to_string()),
        ),
        ("steps_ok".into(), steps_ok),
        ("issues".into(), summarize_issues(&inc_res.issues)),
    ])
}

fn summarize_conflicts(conflicts: &[decl_lang::core::MergeConflict]) -> JVal {
    JVal::Arr(
        conflicts
            .iter()
            .map(|c| {
                let mut f = vec![("kind".into(), JVal::Str(c.kind.as_str().into()))];
                if let Some(et) = &c.entity_type {
                    f.push(("entity_type".into(), JVal::Str(et.clone())));
                }
                if let Some(k) = &c.key {
                    f.push(("key".into(), JVal::Str(k.clone())));
                }
                if let Some(fld) = &c.field {
                    f.push(("field".into(), JVal::Str(fld.clone())));
                }
                f.push(("path".into(), JVal::Str(c.path.clone())));
                f.push(("decl_path".into(), JVal::Str(c.decl_path.clone())));
                if let Some(b) = &c.base {
                    f.push(("base".into(), JVal::from_core(b)));
                }
                if let Some(l) = &c.left {
                    f.push(("left".into(), JVal::from_core(l)));
                }
                if let Some(r) = &c.right {
                    f.push(("right".into(), JVal::from_core(r)));
                }
                f.push(("message".into(), JVal::Str(c.message.clone())));
                JVal::Obj(f)
            })
            .collect(),
    )
}

fn merge_result_jval(res: &decl_lang::core::MergeCheckResult<CoreValue>) -> JVal {
    let mut f = vec![
        ("ok".into(), JVal::Bool(res.ok)),
        ("policy".into(), JVal::Str(res.policy.as_str().into())),
        (
            "merged_hash".into(),
            res.merged_hash
                .as_ref()
                .map_or(JVal::Null, |h| JVal::Str(h.clone())),
        ),
        (
            "merged_state".into(),
            res.merged_state
                .as_ref()
                .map_or(JVal::Null, JVal::from_core),
        ),
        ("conflicts".into(), summarize_conflicts(&res.conflicts)),
        ("issues".into(), summarize_issues(&res.issues)),
    ];
    let _ = &mut f;
    JVal::Obj(f)
}

fn run_check_concurrent_merge(name: &str, c: &Value) -> JVal {
    let compiled = load_compiled_from_file(v_str(v_get(c, "envelope_file").unwrap()));
    let base = value_to_core_value(v_get(c, "base").unwrap());
    let left = value_to_core_value(v_get(c, "left").unwrap());
    let right = value_to_core_value(v_get(c, "right").unwrap());
    let opts = v_get(c, "options");
    let policy = opt_str(opts, "policy", None)
        .as_deref()
        .and_then(MergePolicy::parse_str);
    let expected_state_hash = opt_str(opts, "expectedStateHash", Some("expected_state_hash"));
    let candidate_merged = opts
        .and_then(|o| v_get(o, "candidateMerged").or_else(|| v_get(o, "candidate_merged")))
        .map(value_to_core_value);

    let inc_res = compiled.check_concurrent_merge(
        base.clone(),
        left.clone(),
        right.clone(),
        Some(&CheckConcurrentMergeOptions {
            policy,
            expected_state_hash: expected_state_hash.clone(),
            candidate_merged: candidate_merged.clone(),
            custom_resolver: None,
            incremental: Some(true),
        }),
    );
    let full_res = compiled.check_concurrent_merge(
        base,
        left,
        right,
        Some(&CheckConcurrentMergeOptions {
            policy,
            expected_state_hash,
            candidate_merged,
            custom_resolver: None,
            incremental: Some(false),
        }),
    );
    assert!(
        diff_equal_jval(&merge_result_jval(&inc_res), &merge_result_jval(&full_res)),
        "incremental vs full mismatch in check_concurrent_merge case {name}"
    );

    let mut fields = vec![
        ("name".into(), JVal::Str(name.into())),
        ("ok".into(), JVal::Bool(inc_res.ok)),
        ("policy".into(), JVal::Str(inc_res.policy.as_str().into())),
        ("incremental_matches_full".into(), JVal::Bool(true)),
    ];
    if let Some(ms) = &inc_res.merged_state {
        fields.push(("merged_state".into(), JVal::from_core(ms)));
    }
    fields.push(("conflicts".into(), summarize_conflicts(&inc_res.conflicts)));
    fields.push(("issues".into(), summarize_issues(&inc_res.issues)));
    JVal::Obj(fields)
}

/// Run every Stage 3 corpus case in `tests/transition/cases.json` from the repository root
/// and return the formatted JSON string matching `tests/transition/expected.json`.
pub fn run() -> String {
    std::env::set_current_dir(repo_root()).unwrap();
    let text = std::fs::read_to_string("tests/transition/cases.json").unwrap();
    let Ok(Value::JArr(cases)) = read_json(&text) else {
        panic!("tests/transition/cases.json must be a JSON array");
    };
    let answers: Vec<JVal> = cases
        .iter()
        .map(|c| {
            let op = v_str(v_get(c, "op").unwrap());
            let name = v_str(v_get(c, "name").unwrap());
            match op {
                "ir_roundtrip" => run_ir_roundtrip(name, c),
                "ir_fail_closed" => run_ir_fail_closed(name, c),
                "diff" => run_diff(name, c),
                "validate_state" => run_validate_state(name, c),
                "check_invariants" => run_check_invariants(name, c),
                "apply" => run_apply(name, c),
                "check" => run_check(name, c),
                "simulate_trace" => run_simulate_trace(name, c),
                "check_trace" => run_check_trace(name, c),
                "check_concurrent_merge" => run_check_concurrent_merge(name, c),
                other => panic!("unknown transition corpus op: {other} ({name})"),
            }
        })
        .collect();
    JVal::Arr(answers).to_pretty(0)
}

#[allow(dead_code)]
fn main() {
    println!("{}", run());
}
