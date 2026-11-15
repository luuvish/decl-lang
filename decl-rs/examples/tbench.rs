//! Stage 3 state transition benchmark driver (same workloads as TypeScript and Python drivers).
//!
//! Uses `decl_lang::core` with zero parser initialization.

use std::time::Instant;

use decl_lang::core::{
    ctx, expr, std_fn, tpl, ApplyTransitionOptions, ArrayOptions, BaseOptions,
    CheckConcurrentMergeOptions, CheckInvariantsOptions, CheckTransitionOptions, CompClauseSpec,
    CompiledTransition, CoreValue, DerivedSpec, FrameDefaultPolicy, FrameSpec, IdentityScope,
    IntOptions, MatchTypeTarget, MergePolicy, MonotonicDirection, MutableEntitySpec, ObjectOptions,
    ObjectRules, SchemaExpr, SchemaType, SimulateTraceOptions, StringOptions, TemplateFragment,
    TraceStepInput, Transition, TransitionDefineSpec, TransitionExprScope, Type,
};
use decl_lang::semantics::{read_json, Value};
use indexmap::IndexMap;
use num_bigint::BigInt;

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

fn core_obj<const N: usize>(items: [(&str, CoreValue); N]) -> CoreValue {
    CoreValue::Object(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

#[derive(Clone)]
struct BenchService {
    id: String,
    host: String,
    port: i64,
    replicas: i64,
    revision: i64,
}

#[derive(Clone)]
struct BenchLink {
    id: String,
    source: String,
    target: String,
}

#[derive(Clone)]
struct BenchTopology {
    services: Vec<BenchService>,
    links: Vec<BenchLink>,
}

impl BenchTopology {
    fn to_core(&self) -> CoreValue {
        let services = self
            .services
            .iter()
            .map(|s| {
                core_obj([
                    ("id", CoreValue::Str(s.id.clone())),
                    ("host", CoreValue::Str(s.host.clone())),
                    ("port", CoreValue::Int(BigInt::from(s.port))),
                    ("replicas", CoreValue::Int(BigInt::from(s.replicas))),
                    ("revision", CoreValue::Int(BigInt::from(s.revision))),
                ])
            })
            .collect();
        let links = self
            .links
            .iter()
            .map(|l| {
                core_obj([
                    ("id", CoreValue::Str(l.id.clone())),
                    ("source", CoreValue::Str(l.source.clone())),
                    ("target", CoreValue::Str(l.target.clone())),
                ])
            })
            .collect();
        core_obj([
            ("services", CoreValue::Array(services)),
            ("links", CoreValue::Array(links)),
        ])
    }

    #[cfg(feature = "serde")]
    fn to_serde_json(&self) -> serde_json::Value {
        let services: Vec<serde_json::Value> = self
            .services
            .iter()
            .map(|s| {
                serde_json::json!({
                    "id": s.id,
                    "host": s.host,
                    "port": s.port,
                    "replicas": s.replicas,
                    "revision": s.revision,
                })
            })
            .collect();
        let links: Vec<serde_json::Value> = self
            .links
            .iter()
            .map(|l| {
                serde_json::json!({
                    "id": l.id,
                    "source": l.source,
                    "target": l.target,
                })
            })
            .collect();
        serde_json::json!({
            "services": services,
            "links": links,
        })
    }
}

fn build_bench_transition_contract() -> CompiledTransition {
    let port = Type::integer(IntOptions {
        name: Some("Port".into()),
        minimum: Some(BigInt::from(1)),
        maximum: Some(BigInt::from(65535)),
        ..Default::default()
    });
    let link_ref = Type::ref_type("Link", None, BaseOptions::default());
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
                            std_fn::array::count(ctx::referrers(link_ref.clone(), "target")),
                        ),
                    ),
                ]),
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
            ("services", Type::array(&service, ArrayOptions::default())),
            ("links", Type::array(&link, ArrayOptions::default())),
        ]),
        ObjectOptions {
            name: Some("Topology".into()),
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

    let rebalance_event = Type::object(
        props_map([
            ("type", Type::literal("rebalance", BaseOptions::default())),
            (
                "targets",
                Type::array(
                    &Type::string(StringOptions::default()),
                    ArrayOptions::default(),
                ),
            ),
        ]),
        ObjectOptions {
            name: Some("RebalanceEvent".into()),
            ..Default::default()
        },
    );

    let topology_event = Type::union(
        vec![scale_service_event.clone(), rebalance_event.clone()],
        BaseOptions {
            name: Some("TopologyEvent".into()),
            ..Default::default()
        },
    );

    let mut spec = TransitionDefineSpec::new("BenchTopologyTransitions", topology.clone());
    spec.event = Some(topology_event.clone());
    for (nm, sc) in [
        ("Port", port),
        ("Service", service.clone()),
        ("Link", link.clone()),
        ("Topology", topology),
        ("ScaleServiceEvent", scale_service_event.clone()),
        ("RebalanceEvent", rebalance_event.clone()),
        ("TopologyEvent", topology_event),
    ] {
        spec.types.insert(nm.into(), sc);
    }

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
        Transition::on_matched(&service, Some("bounded_replica_delta"), |s| {
            vec![Transition::assert_rule(
                "replica_jump_limit",
                s.after_entity
                    .prop("replicas")
                    .le(s.before_entity.prop("replicas").add(8)),
                None,
            )]
        }),
    ];

    let after_root = TransitionExprScope::default().after;
    spec.state_invariants = vec![Transition::assert_rule(
        "non_empty_services",
        std_fn::array::count(after_root.prop("services")).ge(1),
        None,
    )];

    let svc_target: MatchTypeTarget = service.clone().into();
    let lnk_target: MatchTypeTarget = link.clone().into();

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
        "rebalance".into(),
        Transition::relation(
            Some("type"),
            Some("rebalance".into()),
            Some(&rebalance_event),
            |s| {
                vec![Transition::assert_rule(
                    "two_targets",
                    std_fn::array::count(s.event.prop("targets")).eq(2),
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

    Transition::define(spec).expect("build_bench_transition_contract failed")
}

fn make_base_topology(size: usize) -> BenchTopology {
    let services = (0..size)
        .map(|i| BenchService {
            id: format!("svc-{i}"),
            host: format!("10.0.{}.{}", i / 250, (i % 250) + 1),
            port: 8000 + (i as i64 % 1000),
            replicas: 500 + (i as i64 % 3),
            revision: 1,
        })
        .collect();
    let links = (0..size)
        .map(|i| BenchLink {
            id: format!("lnk-{i}"),
            source: format!("$.services[{i}]"),
            target: format!("$.services[{}]", (i + 1) % size),
        })
        .collect();
    BenchTopology { services, links }
}

fn make_reordered_topology(base: &BenchTopology, idx_a: usize, idx_b: usize) -> BenchTopology {
    let mut next = base.clone();
    next.services.swap(idx_a, idx_b);
    let path_a = format!("$.services[{idx_a}]");
    let path_b = format!("$.services[{idx_b}]");
    let swap_ref = |p: &str| -> String {
        if p == path_a {
            path_b.clone()
        } else if p == path_b {
            path_a.clone()
        } else {
            p.to_string()
        }
    };
    for lnk in &mut next.links {
        lnk.source = swap_ref(&lnk.source);
        lnk.target = swap_ref(&lnk.target);
    }
    next
}

fn make_scale_event(service_id: &str, replicas: i64) -> CoreValue {
    core_obj([
        ("type", CoreValue::Str("scale_service".into())),
        ("service_id", CoreValue::Str(service_id.to_string())),
        ("replicas", CoreValue::Int(BigInt::from(replicas))),
    ])
}

fn make_rebalance_event(a: usize, b: usize) -> CoreValue {
    core_obj([
        ("type", CoreValue::Str("rebalance".into())),
        (
            "targets",
            CoreValue::Array(vec![
                CoreValue::Str(format!("svc-{a}")),
                CoreValue::Str(format!("svc-{b}")),
            ]),
        ),
    ])
}

fn measure<F: FnMut(usize)>(
    suite: &str,
    mode: &str,
    size: usize,
    ops: usize,
    warmups: usize,
    samples: usize,
    mut f: F,
) -> String {
    let mut times = Vec::with_capacity(samples);
    for i in 0..warmups + samples {
        let start = Instant::now();
        f(i);
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        if i >= warmups {
            times.push(elapsed);
        }
    }
    let mut sorted = times.clone();
    sorted.sort_by(f64::total_cmp);
    let median_ms = sorted[samples / 2];
    let per_op_us = (median_ms * 1000.0) / ops as f64;
    let ops_per_sec = (ops as f64 * 1000.0) / median_ms;
    format!(
        "{{\"suite\":\"{suite}\",\"mode\":\"{mode}\",\"size\":{size},\"ops\":{ops},\"samples_ms\":{times:?},\"median_ms\":{median_ms},\"per_op_us\":{per_op_us},\"ops_per_sec\":{ops_per_sec}}}"
    )
}

fn main() {
    let file = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "tests/benchmarks/transition.json".into());
    let config = read_json(&std::fs::read_to_string(file).unwrap())
        .ok()
        .unwrap();
    let Value::JArr(sizes) = json_get(&config, "sizes") else {
        panic!("sizes expected");
    };
    let steps = json_usize(json_get(&config, "steps"));
    let warmups = json_usize(json_get(&config, "warmups"));
    let samples = json_usize(json_get(&config, "samples"));
    let total_iters = warmups + samples;

    let size_vals: Vec<usize> = sizes.iter().map(json_usize).collect();
    let mut rows = Vec::new();

    for &size in &size_vals {
        let base_topo = make_base_topology(size);
        let base = base_topo.to_core();
        let base_copy = base_topo.clone().to_core();

        let mut reordered_by_iter: Vec<Vec<CoreValue>> = Vec::with_capacity(total_iters);
        let mut scale_by_iter: Vec<Vec<CoreValue>> = Vec::with_capacity(total_iters);
        let mut trace_by_iter: Vec<Vec<TraceStepInput>> = Vec::with_capacity(total_iters);
        let mut rebalance_by_iter: Vec<Vec<(CoreValue, CoreValue)>> =
            Vec::with_capacity(total_iters);
        let mut merge_by_iter: Vec<(CoreValue, CoreValue)> = Vec::with_capacity(total_iters);

        #[cfg(feature = "serde")]
        let base_serde = base_topo.to_serde_json();
        #[cfg(feature = "serde")]
        let mut scale_serde_by_iter: Vec<Vec<serde_json::Value>> = Vec::with_capacity(total_iters);

        for iter in 0..total_iters {
            let mut reord_row = Vec::with_capacity(steps);
            let mut scale_row = Vec::with_capacity(steps);
            let mut trace_row = Vec::with_capacity(steps);
            let mut reb_row = Vec::with_capacity(steps);
            #[cfg(feature = "serde")]
            let mut scale_serde_row = Vec::with_capacity(steps);

            let offset = (iter / 2) + 1;
            for k in 0..steps {
                let a_reord = (iter * steps + k) % size;
                let b_reord = (a_reord + offset + k) % size;
                let b_safe = if b_reord == a_reord {
                    (a_reord + 1) % size
                } else {
                    b_reord
                };
                reord_row.push(make_reordered_topology(&base_topo, a_reord, b_safe).to_core());

                let svc_idx = (k * 7) % size;
                let replicas_val = 100i64 + (iter * steps + k) as i64;
                let ev = make_scale_event(&format!("svc-{svc_idx}"), replicas_val);
                trace_row.push(TraceStepInput::event_only(ev.clone()));
                scale_row.push(ev);

                #[cfg(feature = "serde")]
                scale_serde_row.push(serde_json::json!({
                    "type": "scale_service",
                    "service_id": format!("svc-{svc_idx}"),
                    "replicas": replicas_val,
                }));

                let a = ((iter / 8) * 11 + k * 5) % size;
                let b = (a + 1) % size;
                let delta = 1i64 + (iter % 8) as i64;
                let mut cand = base_topo.clone();
                cand.services[a].replicas += delta;
                cand.services[a].revision += 1;
                cand.services[b].replicas -= delta;
                cand.services[b].revision += 1;
                reb_row.push((make_rebalance_event(a, b), cand.to_core()));
            }
            reordered_by_iter.push(reord_row);
            scale_by_iter.push(scale_row);
            trace_by_iter.push(trace_row);
            rebalance_by_iter.push(reb_row);
            #[cfg(feature = "serde")]
            scale_serde_by_iter.push(scale_serde_row);

            let m_delta = 1i64 + (iter % 8) as i64;
            let left_idx = iter % 10;
            let right_idx = size - 1 - (iter % 10);
            let mut left = base_topo.clone();
            left.services[left_idx].replicas += m_delta;
            left.services[left_idx].revision += 1;
            let mut right = base_topo.clone();
            right.services[right_idx].replicas += m_delta;
            right.services[right_idx].revision += 1;
            merge_by_iter.push((left.to_core(), right.to_core()));
        }

        let inc_true_inv = CheckInvariantsOptions {
            incremental: Some(true),
        };
        let inc_false_inv = CheckInvariantsOptions {
            incremental: Some(false),
        };
        let inc_true_apply = ApplyTransitionOptions {
            transition: None,
            incremental: Some(true),
        };
        let inc_false_apply = ApplyTransitionOptions {
            transition: None,
            incremental: Some(false),
        };
        let inc_true_trace = SimulateTraceOptions {
            max_steps: None,
            stop_on_error: Some(true),
            incremental: Some(true),
        };
        let inc_false_trace = SimulateTraceOptions {
            max_steps: None,
            stop_on_error: Some(true),
            incremental: Some(false),
        };
        let rel_check_opts = CheckTransitionOptions {
            transition: None,
            incremental: Some(true),
            enforce_deterministic_match: Some(true),
        };
        let merge_opts = CheckConcurrentMergeOptions {
            policy: Some(MergePolicy::DisjointEntityMerge),
            incremental: Some(true),
            ..Default::default()
        };

        // Pre-verify incremental === full equivalence once before timing.
        let eq_contract = build_bench_transition_contract();
        let eq_stutter_inc =
            eq_contract.check_invariants(base.clone(), base_copy.clone(), Some(&inc_true_inv));
        let eq_stutter_full =
            eq_contract.check_invariants(base.clone(), base_copy.clone(), Some(&inc_false_inv));
        assert!(eq_stutter_inc.ok);
        assert_eq!(eq_stutter_inc.stuttering, Some(true));
        assert_eq!(eq_stutter_inc.after_hash, eq_stutter_full.after_hash);

        let eq_reord_inc = eq_contract.check_invariants(
            base.clone(),
            reordered_by_iter[0][0].clone(),
            Some(&inc_true_inv),
        );
        let eq_reord_full = eq_contract.check_invariants(
            base.clone(),
            reordered_by_iter[0][0].clone(),
            Some(&inc_false_inv),
        );
        assert!(eq_reord_inc.ok);
        assert_eq!(eq_reord_inc.stuttering, Some(false));
        let diff_reord = eq_reord_inc.diff.as_ref().unwrap();
        assert_eq!(diff_reord.by_type.get("Service").unwrap().moved.len(), 2);
        assert_eq!(diff_reord.by_type.get("Service").unwrap().modified.len(), 0);
        assert_eq!(diff_reord.by_type.get("Link").unwrap().modified.len(), 0);
        assert_eq!(eq_reord_inc.after_hash, eq_reord_full.after_hash);

        for ev in &scale_by_iter[0] {
            let ap_inc = eq_contract.apply(base.clone(), ev.clone(), Some(&inc_true_apply));
            let ap_full = eq_contract.apply(base.clone(), ev.clone(), Some(&inc_false_apply));
            assert!(ap_inc.ok && ap_inc.issues.is_empty());
            assert_eq!(ap_inc.after_hash, ap_full.after_hash);
        }
        let tr_inc = eq_contract.simulate_trace(
            base.clone(),
            trace_by_iter[0].clone(),
            Some(&inc_true_trace),
        );
        let tr_full = eq_contract.simulate_trace(
            base.clone(),
            trace_by_iter[0].clone(),
            Some(&inc_false_trace),
        );
        assert!(tr_inc.ok && tr_inc.steps.len() == steps);
        assert_eq!(tr_inc.final_hash, tr_full.final_hash);

        let c_stutter_inc = build_bench_transition_contract();
        rows.push(measure(
            "topology_incremental",
            "stutter_check_inc",
            size,
            steps,
            warmups,
            samples,
            |_| {
                for _ in 0..steps {
                    let res = c_stutter_inc.check_invariants(
                        base.clone(),
                        base_copy.clone(),
                        Some(&inc_true_inv),
                    );
                    assert!(res.ok && res.stuttering == Some(true));
                }
            },
        ));

        let c_stutter_full = build_bench_transition_contract();
        rows.push(measure(
            "topology_incremental",
            "stutter_check_full",
            size,
            steps,
            warmups,
            samples,
            |_| {
                for _ in 0..steps {
                    let res = c_stutter_full.check_invariants(
                        base.clone(),
                        base_copy.clone(),
                        Some(&inc_false_inv),
                    );
                    assert!(res.ok && res.stuttering == Some(true));
                }
            },
        ));

        let c_reord_inc = build_bench_transition_contract();
        rows.push(measure(
            "topology_incremental",
            "reorder_invariant_inc",
            size,
            steps,
            warmups,
            samples,
            |iter| {
                for cand in &reordered_by_iter[iter] {
                    let res = c_reord_inc.check_invariants(
                        base.clone(),
                        cand.clone(),
                        Some(&inc_true_inv),
                    );
                    assert!(res.ok);
                    assert_eq!(
                        res.diff
                            .as_ref()
                            .unwrap()
                            .by_type
                            .get("Service")
                            .unwrap()
                            .modified
                            .len(),
                        0
                    );
                }
            },
        ));

        let c_reord_full = build_bench_transition_contract();
        rows.push(measure(
            "topology_incremental",
            "reorder_invariant_full",
            size,
            steps,
            warmups,
            samples,
            |iter| {
                for cand in &reordered_by_iter[iter] {
                    let res = c_reord_full.check_invariants(
                        base.clone(),
                        cand.clone(),
                        Some(&inc_false_inv),
                    );
                    assert!(res.ok);
                    assert_eq!(
                        res.diff
                            .as_ref()
                            .unwrap()
                            .by_type
                            .get("Service")
                            .unwrap()
                            .modified
                            .len(),
                        0
                    );
                }
            },
        ));

        let c_apply_inc = build_bench_transition_contract();
        rows.push(measure(
            "topology_incremental",
            "single_apply_inc",
            size,
            steps,
            warmups,
            samples,
            |iter| {
                for ev in &scale_by_iter[iter] {
                    let res = c_apply_inc.apply(base.clone(), ev.clone(), Some(&inc_true_apply));
                    assert!(res.ok && res.issues.is_empty());
                }
            },
        ));

        #[cfg(feature = "serde")]
        {
            let c_apply_serde = build_bench_transition_contract();
            rows.push(measure(
                "topology_incremental",
                "serde_single_apply_inc",
                size,
                steps,
                warmups,
                samples,
                |iter| {
                    for ev in &scale_serde_by_iter[iter] {
                        let res = c_apply_serde.apply_serde(&base_serde, ev, Some(&inc_true_apply));
                        assert!(res.ok && res.issues.is_empty());
                    }
                },
            ));
        }

        let c_apply_full = build_bench_transition_contract();
        rows.push(measure(
            "topology_incremental",
            "single_apply_full",
            size,
            steps,
            warmups,
            samples,
            |iter| {
                for ev in &scale_by_iter[iter] {
                    let res = c_apply_full.apply(base.clone(), ev.clone(), Some(&inc_false_apply));
                    assert!(res.ok && res.issues.is_empty());
                }
            },
        ));

        let c_trace_inc = build_bench_transition_contract();
        rows.push(measure(
            "topology_incremental",
            "trace_simulate_inc",
            size,
            steps,
            warmups,
            samples,
            |iter| {
                let res = c_trace_inc.simulate_trace(
                    base.clone(),
                    trace_by_iter[iter].clone(),
                    Some(&inc_true_trace),
                );
                assert!(res.ok && res.steps.len() == steps);
            },
        ));

        let c_trace_full = build_bench_transition_contract();
        rows.push(measure(
            "topology_incremental",
            "trace_simulate_full",
            size,
            steps,
            warmups,
            samples,
            |iter| {
                let res = c_trace_full.simulate_trace(
                    base.clone(),
                    trace_by_iter[iter].clone(),
                    Some(&inc_false_trace),
                );
                assert!(res.ok && res.steps.len() == steps);
            },
        ));

        let c_rel_check = build_bench_transition_contract();
        rows.push(measure(
            "topology_incremental",
            "relation_frame_check",
            size,
            steps,
            warmups,
            samples,
            |iter| {
                for (ev, cand) in &rebalance_by_iter[iter] {
                    let res = c_rel_check.check(
                        base.clone(),
                        ev.clone(),
                        cand.clone(),
                        Some(&rel_check_opts),
                    );
                    assert!(res.ok && res.issues.is_empty());
                }
            },
        ));

        let c_merge = build_bench_transition_contract();
        rows.push(measure(
            "topology_incremental",
            "concurrent_merge_disjoint",
            size,
            1,
            warmups,
            samples,
            |iter| {
                let (ref left, ref right) = merge_by_iter[iter];
                let res = c_merge.check_concurrent_merge(
                    base.clone(),
                    left.clone(),
                    right.clone(),
                    Some(&merge_opts),
                );
                assert!(res.ok && res.conflicts.is_empty());
            },
        ));

        if size == size_vals[0] {
            let c_cached = build_bench_transition_contract();
            rows.push(measure(
                "compile_reuse",
                "cached_transition",
                size,
                steps,
                warmups,
                samples,
                |iter| {
                    for ev in &scale_by_iter[iter] {
                        let res = c_cached.apply(base.clone(), ev.clone(), Some(&inc_true_apply));
                        assert!(res.ok && res.issues.is_empty());
                    }
                },
            ));
            rows.push(measure(
                "compile_reuse",
                "uncached_transition",
                size,
                steps,
                warmups,
                samples,
                |iter| {
                    for ev in &scale_by_iter[iter] {
                        let fresh = build_bench_transition_contract();
                        let res = fresh.apply(base.clone(), ev.clone(), Some(&inc_true_apply));
                        assert!(res.ok && res.issues.is_empty());
                    }
                },
            ));
        }
    }

    println!("[{}]", rows.join(","));
}
