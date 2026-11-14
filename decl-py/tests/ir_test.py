"""The IR corpus (tests/ir/) through `decl.core`: every case's answer
(scripts/ir_corpus.py) against tests/ir/expected.json, checking exact key order."""

from __future__ import annotations

import importlib.util
import json
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
_spec = importlib.util.spec_from_file_location("ir_corpus", ROOT / "decl-py/scripts/ir_corpus.py")
assert _spec and _spec.loader
ir_corpus = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(ir_corpus)

EXPECTED = json.loads((ROOT / "tests/ir/expected.json").read_text(encoding="utf-8"))
ANSWERS = ir_corpus.run_all()


@pytest.mark.parametrize("i", range(len(EXPECTED)), ids=[e["name"] for e in EXPECTED])
def test_case(i: int) -> None:
    assert i < len(ANSWERS), "fewer answers than expected"
    assert json.dumps(ANSWERS[i]) == json.dumps(EXPECTED[i])


def test_every_case_answered() -> None:
    assert len(ANSWERS) == len(EXPECTED)
