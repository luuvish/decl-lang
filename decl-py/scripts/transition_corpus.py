#!/usr/bin/env python3
"""Python Stage 3 transition corpus runner matching TS and Rust byte-for-byte."""

from __future__ import annotations

import json
import math
import os
from pathlib import Path
from typing import Any

from decl.core import (
    TRANSITION_IR_VERSION,
    Assert,
    CompiledTransition,
    Diagnostic,
    SchemaExpr,
    Transition,
    TransitionError,
    Type,
    When,
    compile_transition,
    compile_transition_json,
    core_value_to_json,
    ctx,
    cv,
    parse_json_lossless,
    parse_transition_ir,
    serialize_transition_ir,
    state_hash,
    std,
    tpl,
    validate_transition_ir,
)

ROOT = Path(__file__).resolve().parents[2]
JS_MIN_SAFE_INT = -9_007_199_254_740_991
JS_MAX_SAFE_INT = 9_007_199_254_740_991


def _jast_get(node: Any, key: str, default: Any = None) -> Any:
    if hasattr(node, "entries"):
        for k, v in node.entries:
            if k == key:
                return v
    elif isinstance(node, dict):
        return node.get(key, default)
    return default


def _jast_has(node: Any, key: str) -> bool:
    if hasattr(node, "entries"):
        return any(k == key for k, _ in node.entries)
    if isinstance(node, dict):
        return key in node
    return False


def _jast_to_py_plain(node: Any) -> Any:
    if node is None or isinstance(node, (bool, str)):
        return node
    if isinstance(node, int):
        return node
    if isinstance(node, float):
        return 0.0 if node == 0.0 else node
    if isinstance(node, list):
        return [_jast_to_py_plain(x) for x in node]
    if hasattr(node, "entries"):
        return {k: _jast_to_py_plain(v) for k, v in node.entries}
    raise TypeError(f"unexpected JSON AST node: {type(node).__name__}")


def _jast_to_core(node: Any) -> dict[str, Any]:
    if node is None:
        return cv.null()
    if isinstance(node, bool):
        return cv.bool(node)
    if isinstance(node, int):
        return cv.int(node)
    if isinstance(node, float):
        return cv.float(0.0 if node == 0.0 else node)
    if isinstance(node, str):
        return cv.str(node)
    if isinstance(node, list):
        return cv.arr([_jast_to_core(x) for x in node])
    if hasattr(node, "entries"):
        return cv.obj([(str(k), _jast_to_core(v)) for k, v in node.entries])
    raise TypeError(f"unexpected JSON AST node for CoreValue: {type(node).__name__}")


def _decode_state_input(case: Any, obj_key: str, json_key: str) -> dict[str, Any]:
    if _jast_has(case, json_key):
        raw_json = _jast_to_py_plain(_jast_get(case, json_key))
        return _jast_to_core(parse_json_lossless(str(raw_json)))
    return _jast_to_core(_jast_get(case, obj_key))


def _jast_to_step(node: Any) -> Any:
    if hasattr(node, "entries"):
        entries = list(node.entries)
        has_event = any(k == "event" for k, _ in entries)
        has_type = any(k == "type" for k, _ in entries)
        if has_event and not (has_type and len(entries) > 2):
            step_out: dict[str, Any] = {"event": _jast_to_core(_jast_get(node, "event"))}
            if _jast_has(node, "transition"):
                tr = _jast_to_py_plain(_jast_get(node, "transition"))
                if tr is not None:
                    step_out["transition"] = str(tr)
            return step_out
    return _jast_to_core(node)


def _js_num(val: float) -> int | float:
    if val == 0.0:
        return 0
    if math.isfinite(val) and val.is_integer() and JS_MIN_SAFE_INT <= val <= JS_MAX_SAFE_INT:
        return int(val)
    return val


def _core_to_jval(val: Any) -> Any:
    if isinstance(val, dict) and "k" in val:
        k = val["k"]
        if k == "null":
            return None
        if k == "bool":
            return bool(val["v"])
        if k == "int":
            n = int(val["v"])
            return n if JS_MIN_SAFE_INT <= n <= JS_MAX_SAFE_INT else str(n)
        if k == "float":
            return _js_num(float(val["v"]))
        if k == "string":
            return str(val["v"])
        if k == "array":
            return [_core_to_jval(it) for it in val["items"]]
        if k == "object":
            return {str(fk): _core_to_jval(fv) for fk, fv in val["entries"]}
    if isinstance(val, bool):
        return val
    if isinstance(val, int):
        return val if JS_MIN_SAFE_INT <= val <= JS_MAX_SAFE_INT else str(val)
    if isinstance(val, float):
        return _js_num(val)
    if isinstance(val, list):
        return [_core_to_jval(x) for x in val]
    if isinstance(val, dict):
        return {str(k): _core_to_jval(v) for k, v in val.items()}
    return val


def _norm_issue(issue: dict[str, Any]) -> dict[str, Any]:
    out: dict[str, Any] = {"phase": issue["phase"]}
    if issue.get("code") is not None:
        out["code"] = issue["code"]
    if issue.get("id") is not None:
        out["id"] = issue["id"]
    out["severity"] = issue["severity"]
    out["message"] = issue["message"]
    out["path"] = issue["path"]
    out["decl_path"] = issue["decl_path"]
    if issue.get("before_path") is not None:
        out["before_path"] = issue["before_path"]
    if issue.get("after_path") is not None:
        out["after_path"] = issue["after_path"]
    if issue.get("event_path") is not None:
        out["event_path"] = issue["event_path"]
    if issue.get("entity") is not None:
        out["entity"] = issue["entity"]
    return out


def _norm_issues(issues: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return [_norm_issue(i) for i in issues]


def _norm_conflict(c: dict[str, Any]) -> dict[str, Any]:
    out: dict[str, Any] = {"kind": c["kind"]}
    if c.get("entity_type") is not None:
        out["entity_type"] = c["entity_type"]
    if c.get("key") is not None:
        out["key"] = c["key"]
    if c.get("field") is not None:
        out["field"] = c["field"]
    out["path"] = c["path"]
    out["decl_path"] = c["decl_path"]
    for ck in ("base", "left", "right"):
        if ck in c and c[ck] is not None:
            out[ck] = _core_to_jval(c[ck])
    out["message"] = c["message"]
    return out


def build_topology_transition_contract() -> CompiledTransition:
    """Build the TopologyTransitions contract using the Python fluent DSL."""
    port = Type.Integer(minimum=1, maximum=65535, name="Port")
    link_ref = Type.RefType("Link")
    high_replicas = Diagnostic(
        "high_replicas",
        [("replicas", Type.Integer())],
        severity="warn",
        message=lambda replicas: tpl("replica count ", replicas, " exceeds 16"),
    )

    service = Type.Object(
        {
            "id": Type.String(),
            "host": Type.String(),
            "port": port,
            "replicas": Type.Default(Type.Integer(minimum=1), 1),
            "revision": Type.Default(Type.Integer(minimum=1), 1),
            "quota_bytes": Type.Default(Type.BigInt(), 0),
            "load_factor": Type.Default(Type.Number(), 1.0),
        },
        lambda s: {
            "derived": {
                "endpoint": (Type.String(), tpl(s.host, ":", s.port)),
                "inbound_count": (
                    Type.Integer(),
                    std.array.count(ctx.referrers(link_ref, "target")),
                ),
            },
            "asserts": [Assert("scaled", s.replicas.le(16), diag=high_replicas(s.replicas))],
        },
        name="Service",
    )

    link = Type.Object(
        {
            "id": Type.String(),
            "source": Type.Ref(service),
            "target": Type.Ref(service),
        },
        name="Link",
    )

    topology = Type.Object(
        {
            "services": Type.Array(service),
            "links": Type.Array(link),
        },
        name="Topology",
    )

    service_input = Type.Object(
        {
            "id": Type.String(),
            "host": Type.String(),
            "port": port,
            "replicas": Type.Default(Type.Integer(minimum=1), 1),
            "revision": Type.Default(Type.Integer(minimum=1), 1),
            "quota_bytes": Type.Default(Type.BigInt(), 0),
            "load_factor": Type.Default(Type.Number(), 1.0),
        },
        name="ServiceInput",
    )

    link_input = Type.Object(
        {
            "id": Type.String(),
            "source": Type.String(),
            "target": Type.String(),
        },
        name="LinkInput",
    )

    add_service_event = Type.Object(
        {
            "type": Type.Literal("add_service"),
            "service": service_input,
        },
        name="AddServiceEvent",
    )

    add_link_event = Type.Object(
        {
            "type": Type.Literal("add_link"),
            "link": link_input,
        },
        name="AddLinkEvent",
    )

    scale_service_event = Type.Object(
        {
            "type": Type.Literal("scale_service"),
            "service_id": Type.String(),
            "replicas": Type.Integer(),
        },
        name="ScaleServiceEvent",
    )

    rebalance_replicas_event = Type.Object(
        {
            "type": Type.Literal("rebalance_replicas"),
            "targets": Type.Array(Type.String()),
        },
        name="RebalanceReplicasEvent",
    )

    topology_event = Type.Union(
        [add_service_event, add_link_event, scale_service_event, rebalance_replicas_event],
        name="TopologyEvent",
    )

    return Transition.define(
        name="TopologyTransitions",
        state=topology,
        event=topology_event,
        types={
            "Port": port,
            "Service": service,
            "Link": link,
            "Topology": topology,
            "ServiceInput": service_input,
            "LinkInput": link_input,
            "TopologyEvent": topology_event,
        },
        diagnostics=[high_replicas],
        identities=[
            Transition.identity(service, ["id"], scope="universe"),
            Transition.identity(link, ["id"], scope="universe"),
        ],
        entity_invariants=[
            Transition.immutable(service, ["id"], name="stable_service_id"),
            Transition.immutable(link, ["source", "target"], name="stable_link_endpoints"),
            Transition.monotonic(
                service, "revision", "non_decreasing", name="revision_non_decreasing"
            ),
        ],
        transitions={
            "add_service": Transition.fn(
                tag_field="type",
                tag_value="add_service",
                event=add_service_event,
                preconditions=lambda c: [
                    Assert(
                        "unique_service_id",
                        c.event.service.id.in_(c.before_entities.Service).not_(),
                    )
                ],
                compute=lambda c: c.before.with_(
                    {
                        "services": SchemaExpr.arr(
                            SchemaExpr.spread(c.before.services), c.event.service
                        )
                    }
                ),
            ),
            "add_link": Transition.fn(
                tag_field="type",
                tag_value="add_link",
                event=add_link_event,
                preconditions=lambda c: [
                    Assert(
                        "unique_link_id",
                        c.event.link.id.in_(c.before_entities.Link).not_(),
                    )
                ],
                compute=lambda c: c.before.with_(
                    {"links": SchemaExpr.arr(SchemaExpr.spread(c.before.links), c.event.link)}
                ),
            ),
            "scale_service": Transition.fn(
                tag_field="type",
                tag_value="scale_service",
                event=scale_service_event,
                preconditions=lambda c: [
                    Assert("service_exists", c.event.service_id.in_(c.before_entities.Service)),
                    Assert("positive_replicas", c.event.replicas.ge(1)),
                ],
                compute=lambda c: c.before.with_(
                    {
                        "services": c.before.services.select(
                            lambda s: SchemaExpr.if_(
                                s.prop("id").eq(c.event.service_id),
                                s.with_(
                                    {
                                        "replicas": c.event.replicas,
                                        "revision": s.prop("revision").add(1),
                                    }
                                ),
                                s,
                            ),
                            as_="s",
                        )
                    }
                ),
            ),
            "rebalance_replicas": Transition.relation(
                tag_field="type",
                tag_value="rebalance_replicas",
                event=rebalance_replicas_event,
                preconditions=lambda c: [
                    Assert("at_least_two_targets", std.array.count(c.event.targets).ge(2))
                ],
                frame={
                    "default": "preserve_unmentioned",
                    "mutable_entities": [
                        {
                            "type": service,
                            "keys_expr": lambda c: c.event.targets,
                            "fields": ["replicas", "revision"],
                        }
                    ],
                    "forbid_add": [service, link],
                    "forbid_remove": [service, link],
                },
                postconditions=lambda c: [
                    Assert(
                        "conserve_total_replicas",
                        std.array.sum(
                            c.after.services.select(lambda s: s.prop("replicas"), as_="s")
                        ).eq(
                            std.array.sum(
                                c.before.services.select(lambda s: s.prop("replicas"), as_="s")
                            )
                        ),
                    )
                ],
            ),
        },
    )


def build_router_ports_contract() -> CompiledTransition:
    """Build the RouterPorts parent-scoped identity contract using the Python DSL."""
    port_item = Type.Object(
        {
            "name": Type.String(),
            "speed_gbps": Type.Integer(minimum=1),
        },
        name="PortItem",
    )
    router = Type.Object(
        {
            "id": Type.String(),
            "ports": Type.Array(port_item),
        },
        name="Router",
    )
    network_state = Type.Object(
        {
            "routers": Type.Array(router),
        },
        name="NetworkState",
    )
    return Transition.define(
        name="RouterPorts",
        state=network_state,
        types={"PortItem": port_item, "Router": router, "NetworkState": network_state},
        identities=[
            Transition.identity(router, ["id"], scope="universe"),
            Transition.identity(port_item, ["name"], scope="parent"),
        ],
    )


def build_strict_invariants_contract() -> CompiledTransition:
    """Build the StrictInvariants contract using the Python DSL."""
    edge_ref = Type.RefType("Edge")
    node = Type.Object(
        {
            "id": Type.String(),
            "seq": Type.Integer(minimum=0),
            "gen": Type.Integer(minimum=0),
            "active": Type.Boolean(),
        },
        lambda _: {
            "derived": {
                "inbound_count": (
                    Type.Integer(),
                    std.array.count(ctx.referrers(edge_ref, "target")),
                )
            }
        },
        name="Node",
    )
    edge = Type.Object(
        {
            "id": Type.String(),
            "source": Type.Ref(node),
            "target": Type.Ref(node),
        },
        name="Edge",
    )
    graph_state = Type.Object(
        {
            "nodes": Type.Array(node),
            "edges": Type.Array(edge),
            "max_nodes": Type.Default(Type.Integer(minimum=1), 10),
        },
        name="GraphState",
    )
    return Transition.define(
        name="StrictInvariants",
        state=graph_state,
        types={"Node": node, "Edge": edge, "GraphState": graph_state},
        identities=[
            Transition.identity(node, ["id"], scope="universe"),
            Transition.identity(edge, ["id"], scope="universe"),
        ],
        entity_invariants=[
            Transition.immutable(node, ["id"], name="stable_node_id"),
            Transition.monotonic(node, "gen", "strictly_increasing", name="strict_gen"),
            Transition.monotonic(node, "seq", "non_decreasing", name="nondec_seq"),
            Transition.on_added(
                node,
                lambda c: Assert("initial_gen_positive", c.after_entity.gen.ge(1)),
                name="node_added_gen",
            ),
            Transition.on_removed(
                node,
                lambda c: Assert("cannot_remove_active", c.before_entity.active.not_()),
                name="node_remove_inactive",
            ),
            Transition.on_matched(
                node,
                lambda c: [
                    When(c.moved, [Assert("active_on_move", c.after_entity.active)]),
                    Assert(
                        "active_keeps_inbound",
                        c.after_entity.active.not_().or_(
                            c.after_entity.inbound_count.ge(c.before_entity.inbound_count)
                        ),
                    ),
                ],
                name="node_matched_rules",
            ),
        ],
        state_invariants=[
            lambda c: [
                Assert("node_count_limit", std.array.count(c.after.nodes).le(c.after.max_nodes))
            ]
        ],
    )


def _load_compiled(rel_path: str) -> CompiledTransition:
    raw_text = Path(rel_path).read_text(encoding="utf-8")
    return compile_transition_json(raw_text)


def _run_ir_roundtrip(case: Any) -> dict[str, Any]:
    name = _jast_to_py_plain(_jast_get(case, "name"))
    env_file = _jast_to_py_plain(_jast_get(case, "envelope_file"))
    raw_text = Path(env_file).read_text(encoding="utf-8")
    parsed1 = parse_transition_ir(raw_text)
    assert parsed1["ok"] and parsed1["envelope"] is not None
    ser1 = serialize_transition_ir(parsed1["envelope"])
    parsed2 = parse_transition_ir(ser1)
    assert parsed2["ok"] and parsed2["envelope"] is not None
    ser2 = serialize_transition_ir(parsed2["envelope"])
    compiled = compile_transition(parsed2["envelope"])
    info = compiled.inspect()
    val_issues = validate_transition_ir(parsed2["envelope"])

    samples_out: list[dict[str, Any]] = []
    for sample in _jast_get(case, "samples", []):
        label = _jast_to_py_plain(_jast_get(sample, "label"))
        a_json = _jast_to_py_plain(_jast_get(sample, "a_json"))
        b_json = _jast_to_py_plain(_jast_get(sample, "b_json"))
        expect_equal = bool(_jast_to_py_plain(_jast_get(sample, "expect_equal")))
        ha = state_hash(_jast_to_core(parse_json_lossless(a_json)), compiled)
        hb = state_hash(_jast_to_core(parse_json_lossless(b_json)), compiled)
        equal = ha == hb
        assert equal == expect_equal, f"stateHash mismatch for sample {label}"
        samples_out.append(
            {
                "label": label,
                "equal": equal,
                "matches_expectation": equal == expect_equal,
            }
        )

    return {
        "name": name,
        "parse_ok": bool(parsed1["ok"] and parsed2["ok"])
        and parsed2["envelope"]["transition_ir_version"] == TRANSITION_IR_VERSION,
        "roundtrip_identical": ser1 == ser2,
        "validate_issues": len(val_issues),
        "transition_names": info["transition_names"],
        "identity_types": [id_spec["type"] for id_spec in info["identities"]],
        "entity_invariant_count": len(info["entity_invariants"]),
        "state_portable": info["state_summary"]["portable"],
        "samples": samples_out,
    }


def _run_ir_fail_closed(case: Any) -> dict[str, Any]:
    name = _jast_to_py_plain(_jast_get(case, "name"))
    variants_out: list[dict[str, Any]] = []
    for var in _jast_get(case, "variants", []):
        label = _jast_to_py_plain(_jast_get(var, "label"))
        raw = _jast_get(var, "raw")
        raw_str = raw if isinstance(raw, str) else json.dumps(_jast_to_py_plain(raw))
        parsed = parse_transition_ir(raw_str)
        if not parsed["ok"] or parsed["envelope"] is None:
            variants_out.append(
                {
                    "label": label,
                    "ok": False,
                    "stage": "parse",
                    "issues": _norm_issues(parsed["diagnostics"]),
                }
            )
            continue
        try:
            compile_transition(parsed["envelope"])
            variants_out.append({"label": label, "ok": True, "stage": "compile", "issues": []})
        except TransitionError as err:
            variants_out.append(
                {
                    "label": label,
                    "ok": False,
                    "stage": "compile",
                    "issues": _norm_issues(err.issues),
                }
            )
    return {"name": name, "variants": variants_out}


def _run_diff(case: Any) -> dict[str, Any]:
    name = _jast_to_py_plain(_jast_get(case, "name"))
    ct = _load_compiled(_jast_to_py_plain(_jast_get(case, "envelope_file")))
    before = _decode_state_input(case, "before", "before_json")
    after = _decode_state_input(case, "after", "after_json")
    res = ct.diff(before, after)
    by_type_summary = {
        t: {
            "added": [x["key"] for x in g["added"]],
            "removed": [x["key"] for x in g["removed"]],
            "moved": [x["key"] for x in g["moved"]],
            "modified": [x["key"] for x in g["modified"]],
            "unchanged": [x["key"] for x in g["unchanged"]],
        }
        for t, g in res["by_type"].items()
    }
    return {
        "name": name,
        "ok": res["ok"],
        "stuttering": res["stuttering"],
        "has_changes": res["has_changes"],
        "same_hash": res["before_hash"] == res["after_hash"],
        "by_type": by_type_summary,
        "changes": res["changes"],
        "issues": _norm_issues(res["issues"]),
    }


def _run_validate_state(case: Any) -> dict[str, Any]:
    name = _jast_to_py_plain(_jast_get(case, "name"))
    ct = _load_compiled(_jast_to_py_plain(_jast_get(case, "envelope_file")))
    state = _decode_state_input(case, "state", "state_json")
    res = ct.validate_state_core(state)
    out: dict[str, Any] = {
        "name": name,
        "ok": res["ok"],
        "portable": res["portable"],
        "has_hash": isinstance(res.get("hash"), str) and len(str(res.get("hash"))) == 64,
    }
    if "value" in res:
        out["value"] = _core_to_jval(res["value"])
    out["issues"] = _norm_issues(res["issues"])
    return out


def _run_check_invariants(case: Any) -> dict[str, Any]:
    name = _jast_to_py_plain(_jast_get(case, "name"))
    ct = _load_compiled(_jast_to_py_plain(_jast_get(case, "envelope_file")))
    before = _decode_state_input(case, "before", "before_json")
    after = _decode_state_input(case, "after", "after_json")
    inc = ct.check_invariants_core(before, after, incremental=True)
    full = ct.check_invariants_core(before, after, incremental=False)
    inc_norm = _norm_issues(inc["issues"])
    full_norm = _norm_issues(full["issues"])
    assert inc["ok"] == full["ok"] and inc_norm == full_norm
    return {
        "name": name,
        "ok": inc["ok"],
        "incremental_matches_full": True,
        "stuttering": inc.get("stuttering", False),
        "before_hash_eq_after_hash": (
            inc.get("before_hash", "") == inc.get("after_hash", "__none__")
        ),
        "issues": inc_norm,
    }


def _run_apply(case: Any) -> dict[str, Any]:
    name = _jast_to_py_plain(_jast_get(case, "name"))
    ct = _load_compiled(_jast_to_py_plain(_jast_get(case, "envelope_file")))
    before = _decode_state_input(case, "before", "before_json")
    event = _jast_to_core(_jast_get(case, "event"))
    opts = _jast_to_py_plain(_jast_get(case, "options", None)) or {}
    transition_name = opts.get("transition")
    inc = ct.apply_core(before, event, transition=transition_name, incremental=True)
    full = ct.apply_core(before, event, transition=transition_name, incremental=False)
    inc_issues = _norm_issues(inc["issues"])
    full_issues = _norm_issues(full["issues"])
    inc_after_json = core_value_to_json(inc["after_state"]) if "after_state" in inc else None
    full_after_json = core_value_to_json(full["after_state"]) if "after_state" in full else None
    assert (
        inc["ok"] == full["ok"]
        and inc.get("transition") == full.get("transition")
        and inc.get("after_hash") == full.get("after_hash")
        and inc_after_json == full_after_json
        and inc_issues == full_issues
    )
    out: dict[str, Any] = {
        "name": name,
        "ok": inc["ok"],
        "portable": inc["portable"],
        "transition": inc.get("transition"),
        "stuttering": inc.get("stuttering", False),
        "incremental_matches_full": True,
    }
    if "after_state" in inc:
        out["after_state"] = _core_to_jval(inc["after_state"])
        if inc["ok"] and inc_after_json is not None:
            out["after_state_json"] = inc_after_json
    if inc.get("diff") is not None:
        out["diff_has_changes"] = bool(inc["diff"]["has_changes"])
    out["warnings_count"] = len(inc["warnings"])
    out["errors_count"] = len(inc["errors"])
    out["issues"] = inc_issues
    return out


def _run_check(case: Any) -> dict[str, Any]:
    name = _jast_to_py_plain(_jast_get(case, "name"))
    ct = _load_compiled(_jast_to_py_plain(_jast_get(case, "envelope_file")))
    before = _decode_state_input(case, "before", "before_json")
    after = _decode_state_input(case, "after", "after_json")
    event = _jast_to_core(_jast_get(case, "event"))
    opts = _jast_to_py_plain(_jast_get(case, "options", None)) or {}
    transition_name = opts.get("transition")
    enforce = bool(
        opts.get("enforce_deterministic_match", opts.get("enforceDeterministicMatch", True))
    )
    inc = ct.check_core(
        before,
        event,
        after,
        transition=transition_name,
        enforce_deterministic_match=enforce,
        incremental=True,
    )
    full = ct.check_core(
        before,
        event,
        after,
        transition=transition_name,
        enforce_deterministic_match=enforce,
        incremental=False,
    )
    inc_issues = _norm_issues(inc["issues"])
    full_issues = _norm_issues(full["issues"])
    inc_after_json = core_value_to_json(inc["after_state"]) if "after_state" in inc else None
    full_after_json = core_value_to_json(full["after_state"]) if "after_state" in full else None
    assert (
        inc["ok"] == full["ok"]
        and inc.get("transition") == full.get("transition")
        and inc.get("after_hash") == full.get("after_hash")
        and inc_after_json == full_after_json
        and inc_issues == full_issues
    )
    out: dict[str, Any] = {
        "name": name,
        "ok": inc["ok"],
        "transition": inc.get("transition"),
        "stuttering": inc.get("stuttering", False),
        "incremental_matches_full": True,
    }
    if "after_state" in inc:
        out["after_state"] = _core_to_jval(inc["after_state"])
    out["issues"] = inc_issues
    return out


def _run_simulate_trace(case: Any) -> dict[str, Any]:
    name = _jast_to_py_plain(_jast_get(case, "name"))
    ct = _load_compiled(_jast_to_py_plain(_jast_get(case, "envelope_file")))
    initial = _jast_to_core(_jast_get(case, "initial"))
    steps = [_jast_to_step(s) for s in _jast_get(case, "steps", [])]
    opts = _jast_to_py_plain(_jast_get(case, "options", None)) or {}
    max_steps = opts.get("max_steps", opts.get("maxSteps"))
    stop_on_error = bool(opts.get("stop_on_error", opts.get("stopOnError", True)))
    inc = ct.simulate_trace_core(
        initial, steps, max_steps=max_steps, stop_on_error=stop_on_error, incremental=True
    )
    full = ct.simulate_trace_core(
        initial, steps, max_steps=max_steps, stop_on_error=stop_on_error, incremental=False
    )
    inc_issues = _norm_issues(inc["issues"])
    full_issues = _norm_issues(full["issues"])
    assert (
        inc["ok"] == full["ok"]
        and inc.get("final_hash") == full.get("final_hash")
        and inc["hashes"] == full["hashes"]
        and inc_issues == full_issues
    )
    out: dict[str, Any] = {
        "name": name,
        "ok": inc["ok"],
        "states_count": len(inc["states"]),
        "hashes_count": len(inc["hashes"]),
        "steps_ok": [
            {
                "index": st["index"],
                "ok": st["ok"],
                "transition": st.get("transition"),
                "stuttering": st.get("stuttering", False),
            }
            for st in inc["steps"]
        ],
    }
    if "final_state" in inc:
        out["final_state"] = _core_to_jval(inc["final_state"])
    out["issues"] = inc_issues
    return out


def _run_check_trace(case: Any) -> dict[str, Any]:
    name = _jast_to_py_plain(_jast_get(case, "name"))
    ct = _load_compiled(_jast_to_py_plain(_jast_get(case, "envelope_file")))
    states = [_jast_to_core(s) for s in _jast_get(case, "states", [])]
    steps = [_jast_to_step(s) for s in _jast_get(case, "steps", [])]
    opts = _jast_to_py_plain(_jast_get(case, "options", None)) or {}
    enforce = bool(
        opts.get("enforce_deterministic_match", opts.get("enforceDeterministicMatch", True))
    )
    inc = ct.check_trace_core(states, steps, enforce_deterministic_match=enforce, incremental=True)
    full = ct.check_trace_core(
        states, steps, enforce_deterministic_match=enforce, incremental=False
    )
    inc_issues = _norm_issues(inc["issues"])
    full_issues = _norm_issues(full["issues"])
    assert inc["ok"] == full["ok"] and inc_issues == full_issues
    return {
        "name": name,
        "ok": inc["ok"],
        "states_count": len(inc["states"]),
        "steps_ok": [
            {
                "index": st["index"],
                "ok": st["ok"],
                "transition": st.get("transition"),
            }
            for st in inc["steps"]
        ],
        "issues": inc_issues,
    }


def _run_check_concurrent_merge(case: Any) -> dict[str, Any]:
    name = _jast_to_py_plain(_jast_get(case, "name"))
    ct = _load_compiled(_jast_to_py_plain(_jast_get(case, "envelope_file")))
    base = _jast_to_core(_jast_get(case, "base"))
    left = _jast_to_core(_jast_get(case, "left"))
    right = _jast_to_core(_jast_get(case, "right"))
    opts = _jast_to_py_plain(_jast_get(case, "options", None)) or {}
    policy = str(opts.get("policy", "disjoint_entity_merge"))
    expected_hash = opts.get("expected_state_hash", opts.get("expectedStateHash"))
    opts_node = _jast_get(case, "options", None)
    cand_node = _jast_get(opts_node, "candidate_merged")
    if cand_node is None:
        cand_node = _jast_get(opts_node, "candidateMerged")
    cand = _jast_to_core(cand_node) if cand_node is not None else None
    inc = ct.check_concurrent_merge_core(
        base,
        left,
        right,
        policy=policy,
        expected_state_hash=expected_hash,
        candidate_merged=cand,
        incremental=True,
    )
    full = ct.check_concurrent_merge_core(
        base,
        left,
        right,
        policy=policy,
        expected_state_hash=expected_hash,
        candidate_merged=cand,
        incremental=False,
    )
    inc_conflicts = [_norm_conflict(c) for c in inc["conflicts"]]
    full_conflicts = [_norm_conflict(c) for c in full["conflicts"]]
    inc_issues = _norm_issues(inc["issues"])
    full_issues = _norm_issues(full["issues"])
    inc_merged_json = core_value_to_json(inc["merged_state"]) if "merged_state" in inc else None
    full_merged_json = core_value_to_json(full["merged_state"]) if "merged_state" in full else None
    assert (
        inc["ok"] == full["ok"]
        and inc.get("merged_hash") == full.get("merged_hash")
        and inc_merged_json == full_merged_json
        and inc_conflicts == full_conflicts
        and inc_issues == full_issues
    )
    out: dict[str, Any] = {
        "name": name,
        "ok": inc["ok"],
        "policy": inc["policy"],
        "incremental_matches_full": True,
    }
    if "merged_state" in inc:
        out["merged_state"] = _core_to_jval(inc["merged_state"])
    out["conflicts"] = inc_conflicts
    out["issues"] = inc_issues
    return out


def _run_case(case: Any) -> dict[str, Any]:
    op = _jast_to_py_plain(_jast_get(case, "op"))
    name = _jast_to_py_plain(_jast_get(case, "name"))
    if op == "ir_roundtrip":
        return _run_ir_roundtrip(case)
    if op == "ir_fail_closed":
        return _run_ir_fail_closed(case)
    if op == "diff":
        return _run_diff(case)
    if op == "validate_state":
        return _run_validate_state(case)
    if op == "check_invariants":
        return _run_check_invariants(case)
    if op == "apply":
        return _run_apply(case)
    if op == "check":
        return _run_check(case)
    if op == "simulate_trace":
        return _run_simulate_trace(case)
    if op == "check_trace":
        return _run_check_trace(case)
    if op == "check_concurrent_merge":
        return _run_check_concurrent_merge(case)
    raise ValueError(f"unknown transition corpus op: {op} ({name})")


def run_all() -> list[dict[str, Any]]:
    """Run all Stage 3 transition corpus cases from the repository root."""
    prev_cwd = Path.cwd()
    os.chdir(ROOT)
    try:
        cases = parse_json_lossless(Path("tests/transition/cases.json").read_text(encoding="utf-8"))
        return [_run_case(c) for c in cases]
    finally:
        os.chdir(prev_cwd)


if __name__ == "__main__":
    print(json.dumps(run_all(), indent=2))
