"""The fair helper's symbol runs and masses match the cooked column."""

import re
import sys
from pathlib import Path

import numpy as np
import pytest
import readcon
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


ZERO = """Random Number Seed
{"con_spec_version":2}
1.0 1.0 1.0
90.0 90.0 90.0
0 0
0 0 0
0


"""


def test_zero_atom_mass_is_empty(tmp_path):
    parsed = readcon.read_con_string(ZERO)[0]
    assert len(parsed) == 0
    assert parsed.mass_column is None
    invented = np.asarray(None, dtype=np.float64)
    assert invented.shape == ()
    assert np.isnan(invented)
    masses = fair.frame_masses(parsed)
    assert masses.shape == (0,)
    assert masses.dtype == np.float64
    assert not np.isnan(masses).any()

    db = ConCorpus(str(tmp_path / "empty"))
    db.append_trajectory_str(1, ZERO, source="empty.con")
    got = db.read_arrays(1, 0)
    assert got["masses"].shape == (1, 0)
    assert not np.isnan(got["masses"]).any()
    assert np.array_equal(np.stack([masses]), got["masses"])
    assert got["symbol_runs"] == [[]]
    db.cook_frame(1, 0)
    cooked = db.read_arrays(1, 0)
    assert np.array_equal(cooked["masses"], got["masses"])
    assert cooked["symbol_runs"] == [[]]


FLOAT32_CU = """Random Number Seed
{"con_spec_version":3,"units":{"energy":"eV","length":"angstrom","mass":"amu"},"storage_dtypes":{"masses":"float32"}}
10.0 10.0 10.0
90.0 90.0 90.0
0 0
0 0 0
1
2
63.546
Cu
Coordinates of Component 1
0.0 0.0 0.0 0 0
1.0 0.0 0.0 0 1
"""


def test_float32_masses_match_read_arrays(tmp_path):
    parsed = readcon.read_con_string(FLOAT32_CU)[0]
    assert len(parsed) == 2
    assert parsed.mass_column is None
    masses = fair.frame_masses(parsed)
    assert masses.shape == (2,)
    assert masses.dtype == np.float64
    widened = np.float64(np.float32(np.float64(63.546)))
    expect = np.array([widened, widened], dtype=np.float64)
    assert np.array_equal(masses, expect)
    # Building atoms fills mass_column from the header mass, which is the
    # text value rather than the float32 column. The helper still widens.
    touched = readcon.read_con_string(FLOAT32_CU)[0]
    assert len(touched.atoms) == 2
    assert touched.mass_column is not None
    assert not np.array_equal(np.asarray(touched.mass_column, dtype=np.float64), expect)
    assert np.array_equal(fair.frame_masses(touched), expect)

    db = ConCorpus(str(tmp_path / "f32"))
    db.append_trajectory_str(1, FLOAT32_CU, source="f32.con")
    got = db.read_arrays(1, 0)
    assert np.array_equal(got["masses"], np.stack([masses]))
    db.cook_frame(1, 0)
    cooked = db.read_arrays(1, 0)
    assert np.array_equal(cooked["masses"], got["masses"])
    assert np.array_equal(cooked["masses"], np.stack([masses]))


def _mass_frame(kind: str, mass: str) -> str:
    return f"""Random Number Seed
{{"con_spec_version":3,"units":{{"energy":"eV","length":"angstrom","mass":"amu"}},"storage_dtypes":{{"masses":"{kind}"}}}}
10.0 10.0 10.0
90.0 90.0 90.0
0 0
0 0 0
1
2
{mass}
Cu
Coordinates of Component 1
0.0 0.0 0.0 0 0
1.0 0.0 0.0 0 1
"""


def _dtype_tokens(blob: bytes) -> set[str]:
    """Spellings embedded in the readcon extension, including a glued table."""
    tokens: set[str] = set()
    needles = ("float", "int", "uint", "complex", "bool", "half", "single", "double")
    for run in re.findall(rb"[a-z][a-z0-9_]{1,96}", blob):
        text = run.decode()
        if len(text) <= 16:
            tokens.add(text)
        if len(text) >= 8 and any(needle in text for needle in needles):
            for start, char in enumerate(text):
                if not char.isalpha():
                    continue
                for length in range(2, 13):
                    end = start + length
                    if end <= len(text):
                        tokens.add(text[start:end])
    return tokens


def mass_storage_kinds() -> tuple[str, ...]:
    """Every mass storage kind this readcon accepts.

    The names come from the installed extension, not a hand-written subset.
    A kind the library starts accepting shows up in that binary and is probed.
    A spelling is accepted when parsing it projects the column (``mass_column``
    is unset) or rewrites ``storage_dtypes`` to the canonical schema. The
    rewritten schema also names the float64 default.
    """
    extension = next(Path(readcon.__file__).resolve().parent.glob("readcon*.so"))
    accepted: set[str] = set()
    for token in _dtype_tokens(extension.read_bytes()):
        frame = readcon.read_con_string(_mass_frame(token, "63.546"))[0]
        dtypes = frame.metadata.get("storage_dtypes")
        if not isinstance(dtypes, dict):
            continue
        masses = dtypes.get("masses")
        if not isinstance(masses, str):
            continue
        recognized = frame.mass_column is None or set(dtypes) != {"masses"}
        if not recognized:
            continue
        for value in dtypes.values():
            if isinstance(value, str):
                accepted.add(value)
        accepted.add(masses)
    assert accepted, "readcon reported no mass storage kinds"
    return tuple(sorted(accepted))


MASS_KINDS = mass_storage_kinds()


def _masses_match(kind: str, mass: str, tmp_path: Path) -> None:
    text = _mass_frame(kind, mass)
    parsed = readcon.read_con_string(text)[0]
    assert len(parsed) == 2
    masses = fair.frame_masses(parsed)
    assert masses.shape == (2,)
    assert masses.dtype == np.float64
    db = ConCorpus(str(tmp_path / f"{kind}-{mass}"))
    db.append_trajectory_str(1, text, source=f"{kind}.con")
    got = db.read_arrays(1, 0)["masses"]
    assert got.shape == (1, 2)
    assert np.ascontiguousarray(masses).tobytes() == np.ascontiguousarray(got).reshape(-1).tobytes()
    db.cook_frame(1, 0)
    cooked = db.read_arrays(1, 0)["masses"]
    assert cooked.tobytes() == got.tobytes()


@pytest.mark.parametrize("kind", MASS_KINDS)
def test_every_mass_storage_kind_matches_read_arrays(kind, tmp_path):
    assert set(MASS_KINDS) == set(fair.mass_storage_kinds())
    _masses_match(kind, "63.546", tmp_path)
    # 300 does not fit in 8-bit storage. Rust ``as`` saturates
    # (int8 -> 127, uint8 -> 255) instead of wrapping.
    if kind in {"int8", "uint8"}:
        _masses_match(kind, "300", tmp_path)
    # Low 32 mantissa bits change a correct f64-to-f16 round and not half's.
    if kind == "float16":
        _masses_match(kind, "1024.5000000000002", tmp_path)
