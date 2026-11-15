"""Stage 3 Decl state transition engine, parity corpus, and adapter tests."""

from __future__ import annotations

import ast
import importlib.util
import json
from dataclasses import dataclass
from pathlib import Path
from typing import Literal, TypedDict

import pytest

from decl.core import (
    Assert,
    QuantityValue,
    RefPath,
    SchemaExpr,
    Transition,
    TransitionError,
    Type,
    resolve_ref,
    std,
    to_guard,
    to_reducer,
    to_safe_reducer,
    wrap_updater,
)

ROOT = Path(__file__).resolve().parents[2]
_CORPUS_PATH = ROOT / "decl-py/scripts/transition_corpus.py"
_spec = importlib.util.spec_from_file_location("transition_corpus", _CORPUS_PATH)
assert _spec is not None and _spec.loader is not None
transition_corpus = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(transition_corpus)

EXPECTED: list[dict[str, object]] = json.loads(
    (ROOT / "tests/transition/expected.json").read_text(encoding="utf-8")
)
ANSWERS: list[dict[str, object]] = transition_corpus.run_all()


@dataclass
class DcItem:
    id: str
    count: int = 1


@dataclass
class DcState:
    items: list[DcItem]


class BumpEventTd(TypedDict):
    type: Literal["bump"]
    id: str
    delta: int


def test_zero_parser_and_treesitter_imports() -> None:
    forbidden_suffixes = ("parse", "_tree_sitter")
    targets = [
        ROOT / "decl-py/src/decl/transition.py",
        ROOT / "decl-py/scripts/transition_corpus.py",
    ]
    for path in targets:
        tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                for alias in node.names:
                    assert alias.name.split(".")[-1] not in forbidden_suffixes, (
                        f"forbidden parser/tree-sitter import {alias.name!r} in {path.name}"
                    )
            elif isinstance(node, ast.ImportFrom):
                mod = node.module or ""
                assert mod.split(".")[-1] not in forbidden_suffixes, (
                    f"forbidden from-import {mod!r} in {path.name}"
                )
                for alias in node.names:
                    assert alias.name not in forbidden_suffixes, (
                        f"forbidden symbol import {alias.name!r} in {path.name}"
                    )


@pytest.mark.parametrize(
    "i",
    range(len(EXPECTED)),
    ids=[str(e["name"]) for e in EXPECTED],
)
def test_corpus_case(i: int) -> None:
    assert i < len(ANSWERS), "fewer answers than expected"
    assert ANSWERS[i] == EXPECTED[i]


def test_corpus_byte_parity_with_expected_json() -> None:
    assert len(ANSWERS) == len(EXPECTED)
    actual_text = f"{json.dumps(ANSWERS, indent=2)}\n"
    expected_text = (ROOT / "tests/transition/expected.json").read_text(encoding="utf-8")
    assert actual_text == expected_text


def test_dsl_convergence_byte_identical_to_checked_in_ir() -> None:
    cases = [
        (
            transition_corpus.build_topology_transition_contract(),
            "tests/transition/topology.transition.json",
        ),
        (
            transition_corpus.build_router_ports_contract(),
            "tests/transition/router_ports.transition.json",
        ),
        (
            transition_corpus.build_strict_invariants_contract(),
            "tests/transition/invariants_strict.transition.json",
        ),
    ]
    for compiled, rel_path in cases:
        serialized = f"{compiled.serialize_ir()}\n"
        checked_in = (ROOT / rel_path).read_text(encoding="utf-8")
        assert serialized == checked_in, f"DSL convergence mismatch for {rel_path}"


def test_dataclass_and_typeddict_state_and_event_contracts() -> None:
    contract = Transition.define(
        name="DataclassTypedDictTransitions",
        state=DcState,
        event=BumpEventTd,
        identities=[Transition.identity(DcItem, ["id"])],
        entity_invariants=[
            Transition.immutable(DcItem, ["id"], name="stable_item_id"),
            Transition.monotonic(DcItem, "count", "non_decreasing", name="nondec_count"),
        ],
        transitions={
            "bump": Transition.fn(
                tag_field="type",
                tag_value="bump",
                event=BumpEventTd,
                preconditions=lambda c: [Assert("positive_delta", c.event.delta.ge(1))],
                compute=lambda c: c.before.with_(
                    {
                        "items": c.before.items.select(
                            lambda it: SchemaExpr.if_(
                                it.prop("id").eq(c.event.id),
                                it.with_({"count": it.prop("count").add(c.event.delta)}),
                                it,
                            ),
                            as_="it",
                        )
                    }
                ),
            )
        },
    )
    initial = DcState(items=[DcItem(id="a", count=2), DcItem(id="b")])
    ev: BumpEventTd = {"type": "bump", "id": "a", "delta": 3}
    res = contract.apply(initial, ev, target_cls=DcState)
    assert res["ok"] is True
    after_state = res["after_state"]
    assert isinstance(after_state, DcState)
    assert after_state.items == [DcItem(id="a", count=5), DcItem(id="b", count=1)]


def test_bigint_vs_max_int_bits_53_e5008() -> None:
    big_val = (1 << 80) + 7
    item_schema = Type.Object(
        {"id": Type.String(), "big_id": Type.BigInt()},
        name="BigItem",
    )
    state_schema = Type.Object({"items": Type.Array(item_schema)}, name="BigState")
    event_schema = Type.Object(
        {"type": Type.Literal("set_big"), "id": Type.String(), "big_id": Type.BigInt()},
        name="SetBig",
    )
    contract = Transition.define(
        name="BigIntContract",
        state=state_schema,
        event=event_schema,
        types={"BigItem": item_schema, "BigState": state_schema, "SetBig": event_schema},
        identities=[Transition.identity(item_schema, ["id"])],
        transitions={
            "set_big": Transition.fn(
                tag_field="type",
                tag_value="set_big",
                event=event_schema,
                compute=lambda c: c.before.with_(
                    {
                        "items": c.before.items.select(
                            lambda it: SchemaExpr.if_(
                                it.prop("id").eq(c.event.id),
                                it.with_({"big_id": c.event.big_id}),
                                it,
                            ),
                            as_="it",
                        )
                    }
                ),
            )
        },
    )

    state_ok = {"items": [{"id": "k1", "big_id": big_val}]}
    val_res = contract.validate_state(state_ok)
    assert val_res["ok"] is True
    assert val_res["value"]["items"][0]["big_id"] == big_val

    app_res = contract.apply(
        {"items": [{"id": "k1", "big_id": 1}]},
        {"type": "set_big", "id": "k1", "big_id": big_val},
    )
    assert app_res["ok"] is True
    assert app_res["after_state"]["items"][0]["big_id"] == big_val

    item_i53 = Type.Object({"id": Type.String(), "num": Type.Integer()}, name="I53Item")
    state_i53 = Type.Object({"items": Type.Array(item_i53)}, name="I53State")
    strict_contract = Transition.define(
        name="Strict53Contract",
        state=state_i53,
        types={"I53Item": item_i53, "I53State": state_i53},
        identities=[Transition.identity(item_i53, ["id"])],
        max_int_bits=53,
        strict_js_safe_int=True,
    )
    fail_res = strict_contract.validate_state({"items": [{"id": "k1", "num": 9007199254740993}]})
    assert fail_res["ok"] is False
    assert "E5008" in [iss.get("code") for iss in fail_res["issues"]]


def test_refpath_quantity_and_resolve_ref_across_transitions() -> None:
    node = Type.Object(
        {"id": Type.String(), "delay": Type.Quantity("Time")},
        name="QNode",
    )
    edge = Type.Object(
        {"id": Type.String(), "target": Type.Ref(node)},
        name="QEdge",
    )
    graph = Type.Object(
        {"nodes": Type.Array(node), "edges": Type.Array(edge)},
        name="QGraph",
    )
    set_delay = Type.Object(
        {"type": Type.Literal("set_delay"), "id": Type.String(), "delay": Type.Quantity("Time")},
        name="SetDelay",
    )
    contract = Transition.define(
        name="QtyRefContract",
        state=graph,
        event=set_delay,
        types={"QNode": node, "QEdge": edge, "QGraph": graph, "SetDelay": set_delay},
        identities=[
            Transition.identity(node, ["id"]),
            Transition.identity(edge, ["id"]),
        ],
        transitions={
            "set_delay": Transition.fn(
                tag_field="type",
                tag_value="set_delay",
                event=set_delay,
                compute=lambda c: c.before.with_(
                    {
                        "nodes": c.before.nodes.select(
                            lambda n: SchemaExpr.if_(
                                n.prop("id").eq(c.event.id),
                                n.with_({"delay": c.event.delay}),
                                n,
                            ),
                            as_="n",
                        )
                    }
                ),
            )
        },
    )

    before = {
        "nodes": [{"id": "n0", "delay": QuantityValue(1500.0, "ms")}],
        "edges": [{"id": "e0", "target": RefPath("$.nodes[0]")}],
    }
    res = contract.apply(
        before,
        {"type": "set_delay", "id": "n0", "delay": QuantityValue(2500.0, "ms")},
    )
    assert res["ok"] is True
    after_state = res["after_state"]
    delay_val = after_state["nodes"][0]["delay"]
    target_ref = after_state["edges"][0]["target"]
    assert isinstance(delay_val, QuantityValue)
    assert delay_val.value == 2.5
    assert delay_val.unit == "s"
    assert isinstance(target_ref, RefPath)
    assert resolve_ref(after_state, target_ref) == after_state["nodes"][0]


def test_fifty_entity_monotonic_stuttering_and_incremental_parity() -> None:
    ent = Type.Object(
        {
            "id": Type.String(),
            "gen": Type.Integer(minimum=0),
            "seq": Type.Integer(minimum=0),
        },
        name="Counter",
    )
    root_st = Type.Object({"items": Type.Array(ent)}, name="CounterState")
    strict_contract = Transition.define(
        name="StrictCounters",
        state=root_st,
        types={"Counter": ent, "CounterState": root_st},
        identities=[Transition.identity(ent, ["id"])],
        entity_invariants=[
            Transition.monotonic(ent, "gen", "strictly_increasing", name="strict_gen"),
            Transition.monotonic(ent, "seq", "non_decreasing", name="nondec_seq"),
        ],
    )
    nondec_contract = Transition.define(
        name="NonDecCounters",
        state=root_st,
        types={"Counter": ent, "CounterState": root_st},
        identities=[Transition.identity(ent, ["id"])],
        entity_invariants=[
            Transition.monotonic(ent, "gen", "non_decreasing", name="nondec_gen"),
            Transition.monotonic(ent, "seq", "non_decreasing", name="nondec_seq"),
        ],
    )

    before = {"items": [{"id": f"e{i:02d}", "gen": i + 1, "seq": i + 1} for i in range(50)]}
    stutter_strict = strict_contract.check_invariants(before, before)
    assert stutter_strict["ok"] is False
    assert len(stutter_strict["errors"]) == 50
    stutter_nondec = nondec_contract.check_invariants(before, before)
    assert stutter_nondec["ok"] is True

    after_single = {
        "items": [
            {"id": f"e{i:02d}", "gen": (i + 2 if i == 0 else i + 1), "seq": i + 1}
            for i in range(50)
        ]
    }
    single_inc = strict_contract.check_invariants(before, after_single, incremental=True)
    single_full = strict_contract.check_invariants(before, after_single, incremental=False)
    assert single_inc["ok"] is False
    assert len(single_inc["errors"]) == 49
    assert single_inc == single_full

    after_all = {"items": [{"id": f"e{i:02d}", "gen": i + 2, "seq": i + 1} for i in range(50)]}
    all_inc = strict_contract.check_invariants(before, after_all, incremental=True)
    all_full = strict_contract.check_invariants(before, after_all, incremental=False)
    assert all_inc["ok"] is True
    assert all_inc == all_full


def test_ecosystem_adapters_reducer_guard_and_updater() -> None:
    account = Type.Object(
        {"id": Type.String(), "balance": Type.Integer(minimum=0)},
        name="Account",
    )
    ledger = Type.Object({"accounts": Type.Array(account)}, name="Ledger")
    deposit = Type.Object(
        {"type": Type.Literal("deposit"), "id": Type.String(), "amount": Type.Integer()},
        name="Deposit",
    )
    rebalance = Type.Object(
        {"type": Type.Literal("rebalance"), "ids": Type.Array(Type.String())},
        name="Rebalance",
    )
    ledger_ev = Type.Union([deposit, rebalance], name="LedgerEvent")

    contract2 = Transition.define(
        name="LedgerAdapters",
        state=ledger,
        event=ledger_ev,
        types={
            "Account": account,
            "Ledger": ledger,
            "Deposit": deposit,
            "Rebalance": rebalance,
            "LedgerEvent": ledger_ev,
        },
        identities=[Transition.identity(account, ["id"])],
        transitions={
            "deposit": Transition.fn(
                tag_field="type",
                tag_value="deposit",
                event=deposit,
                preconditions=lambda c: [Assert("positive_amount", c.event.amount.ge(1))],
                compute=lambda c: c.before.with_(
                    {
                        "accounts": c.before.accounts.select(
                            lambda a: SchemaExpr.if_(
                                a.prop("id").eq(c.event.id),
                                a.with_({"balance": a.prop("balance").add(c.event.amount)}),
                                a,
                            ),
                            as_="a",
                        )
                    }
                ),
            ),
            "rebalance": Transition.relation(
                tag_field="type",
                tag_value="rebalance",
                event=rebalance,
                frame={
                    "default": "preserve_unmentioned",
                    "mutable_entities": [
                        {
                            "type": account,
                            "keys_expr": lambda c: c.event.ids,
                            "fields": ["balance"],
                        }
                    ],
                },
                postconditions=lambda c: [
                    Assert(
                        "conserve_sum",
                        std.array.sum(
                            c.after.accounts.select(lambda a: a.prop("balance"), as_="a")
                        ).eq(
                            std.array.sum(
                                c.before.accounts.select(lambda a: a.prop("balance"), as_="a")
                            )
                        ),
                    )
                ],
            ),
        },
    )
    assert contract2.inspect()["transition_names"] == ["deposit", "rebalance"]

    s0 = {"accounts": [{"id": "a1", "balance": 100}, {"id": "a2", "balance": 50}]}
    reducer = to_reducer(contract2)
    safe_reducer = to_safe_reducer(contract2)
    guard = to_guard(contract2, "deposit")

    assert guard(s0, {"type": "deposit", "id": "a1", "amount": 25}) is True
    assert guard({"context": s0, "event": {"type": "deposit", "id": "a1", "amount": 0}}) is False

    s1 = reducer(s0, {"type": "deposit", "id": "a1", "amount": 25})
    assert s1["accounts"][0]["balance"] == 125
    with pytest.raises(TransitionError):
        reducer(s0, {"type": "deposit", "id": "a1", "amount": 0})

    bad_safe = safe_reducer(s0, {"type": "deposit", "id": "a1", "amount": 0})
    assert bad_safe["ok"] is False

    fn_updater = wrap_updater(
        contract2,
        lambda st, ev: {
            "accounts": [
                {
                    "id": a["id"],
                    "balance": a["balance"] + ev["amount"] if a["id"] == ev["id"] else a["balance"],
                }
                for a in st["accounts"]
            ]
        },
        transition="deposit",
    )
    assert (
        fn_updater(s0, {"type": "deposit", "id": "a1", "amount": 10})["accounts"][0]["balance"]
        == 110
    )

    rel_updater = wrap_updater(
        contract2,
        lambda st, _ev: {
            "accounts": [
                {"id": "a1", "balance": st["accounts"][0]["balance"] - 20},
                {"id": "a2", "balance": st["accounts"][1]["balance"] + 20},
            ]
        },
        transition="rebalance",
    )
    rel_ok = rel_updater(s0, {"type": "rebalance", "ids": ["a1", "a2"]})
    assert rel_ok["accounts"][0]["balance"] == 80
    assert rel_ok["accounts"][1]["balance"] == 70

    bad_rel_updater = wrap_updater(
        contract2,
        lambda st, _ev: {
            "accounts": [
                {"id": "a1", "balance": st["accounts"][0]["balance"] - 10},
                {"id": "a2", "balance": st["accounts"][1]["balance"]},
            ]
        },
        transition="rebalance",
    )
    with pytest.raises(TransitionError):
        bad_rel_updater(s0, {"type": "rebalance", "ids": ["a1", "a2"]})
