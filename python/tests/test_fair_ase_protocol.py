"""The fair helper's symbol runs match the cooked column."""

import sys
from pathlib import Path

from readcon_db import ConCorpus

BENCH = Path(__file__).resolve().parents[2] / "examples" / "benchmarks"
sys.path.insert(0, str(BENCH))

import fair_ase_protocol as fair

SPLIT = """Random Number Seed
{"con_spec_version":2}
10.0 10.0 10.0
90.0 90.0 90.0
0 0
0 0 0
4
1 1 1 1
63.546 63.546 1.00793 1.00793
Cu
Coordinates of Component 1
0.0 0.0 0.0 0 0
Cu
Coordinates of Component 2
1.0 0.0 0.0 0 1
H
Coordinates of Component 3
2.0 0.0 0.0 0 2
H
Coordinates of Component 4
3.0 0.0 0.0 0 3
"""


def _runs(frame_runs):
    return [(str(name), int(count)) for name, count in frame_runs]


def _merged(symbols):
    """The old helper: consecutive equal symbols become one run."""
    runs = []
    for symbol in symbols:
        if runs and runs[-1][0] == symbol:
            name, count = runs[-1]
            runs[-1] = (name, count + 1)
        else:
            runs.append((symbol, 1))
    return runs


def test_adjacent_type_groups_stay_separate(tmp_path):
    symbols = ["Cu", "Cu", "H", "H"]
    counts = fair.type_group_counts(SPLIT)
    assert counts == [1, 1, 1, 1]
    got = fair.symbol_runs(symbols, counts)
    assert got == [("Cu", 1), ("Cu", 1), ("H", 1), ("H", 1)]
    assert _merged(symbols) == [("Cu", 2), ("H", 2)]
    assert got != _merged(symbols)

    # No type table: consecutive atoms of one symbol are one run.
    assert fair.symbol_runs(["Cu", "Cu", "Cu", "Cu"], None) == [("Cu", 4)]
    # A group whose atoms disagree falls back to those atom runs.
    assert fair.symbol_runs(["Cu", "H", "Cu", "H"], [4]) == [
        ("Cu", 1),
        ("H", 1),
        ("Cu", 1),
        ("H", 1),
    ]

    db = ConCorpus(str(tmp_path / "split"))
    db.append_trajectory_str(1, SPLIT, source="split.con")
    text = db.get_frame_text(1, 0)
    uncooked = _runs(db.read_arrays(1, 0)["symbol_runs"][0])
    assert uncooked == fair.symbol_runs_for_text(symbols, text)
    db.cook_frame(1, 0)
    cooked = _runs(db.read_arrays(1, 0)["symbol_runs"][0])
    assert cooked == uncooked
