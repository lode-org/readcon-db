"""The fair helper's symbol runs and masses match the cooked column."""

import os
import re
from pathlib import Path

os.environ.setdefault("RAYON_NUM_THREADS", "1")
os.environ["OMP_NUM_THREADS"] = "1"
os.environ["OPENBLAS_NUM_THREADS"] = "1"
os.environ["MKL_NUM_THREADS"] = "1"
os.environ["NUMEXPR_NUM_THREADS"] = "1"

import fair_ase_protocol as fair
import numpy as np
import pytest
import readcon
from readcon_db import ConCorpus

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
    assert (
        np.ascontiguousarray(masses).tobytes()
        == np.ascontiguousarray(got).reshape(-1).tobytes()
    )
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


def test_lead_rotates_across_twelve_rounds():
    leads = [fair.lead_order(i)[0] for i in range(12)]
    assert leads.count("read_arrays") == 4
    assert leads.count("positions_f64") == 4
    assert leads.count("ase") == 4
    assert fair.lead_order(0) == ("read_arrays", "positions_f64", "ase")
    assert fair.lead_order(1) == ("positions_f64", "ase", "read_arrays")
    assert fair.lead_order(2) == ("ase", "read_arrays", "positions_f64")


def test_bootstrap_restarts_each_generator():
    values = [float(i) for i in range(1, 13)]
    assert fair.bootstrap_type7_interval(values) == fair.bootstrap_type7_interval(
        values
    )
    low, high = fair.bootstrap_type7_interval(values)
    assert low <= fair.median_type7(values) <= high


def test_bulk_path_selector(tmp_path, monkeypatch):
    text, records = fair.build_text_records(1, 2)
    db = ConCorpus(str(tmp_path / "corpus"))
    db.append_trajectory_str(1, text, source="t.con")
    assert db.has_valid_cooked_soa(1, 0) is False
    monkeypatch.setenv("READCON_BULK_PATH", "read_arrays")
    with pytest.raises(AssertionError, match="read_arrays"):
        fair.materialize_xyz(db, 1)
    assert db.recook_all() == 1
    monkeypatch.delenv("READCON_BULK_PATH")
    cooked = fair.materialize_xyz(db, 1)
    assert cooked["bulk_path"] == "read_arrays"
    fair.check_materialized(cooked, records)
    monkeypatch.setenv("READCON_BULK_PATH", "positions_f64")
    parsed = fair.materialize_xyz(db, 1)
    assert parsed["bulk_path"] == "positions_f64"
    assert db.has_valid_cooked_soa(1, 0) is True
    fair.check_materialized(parsed, records)
    assert parsed["symbol_runs"] == cooked["symbol_runs"]


def test_smoke_interleaved_bulk_read(tmp_path, capsys):
    out = tmp_path / "out"
    result = fair.warm_bulk_read(n_atoms=8, n_frames=1, n_samples=2, out=out)
    captured = capsys.readouterr().out
    assert "recooked 1 frames" in captured
    assert "host" not in captured.lower()
    assert result["workload"] == "atoms-8"
    assert result["n"] == 2
    assert result["cache"] == "warm"
    assert result["op"] == "full_read"
    assert "host" not in result
    paths = [row["bulk_path"] for row in result["rows"]]
    assert paths == ["read_arrays", "positions_f64", None]
    assert [row["tool"] for row in result["rows"]] == [
        "readcon-db",
        "readcon-db",
        "ASE",
    ]
    for row in result["rows"]:
        assert row["fidelity"] == "exact"
        assert row["n"] == 2
        assert row["warmup"] == 1
        assert len(row["samples_s"]) == 2
        assert row["ci99_low_s"] <= row["median_s"] <= row["ci99_high_s"]
    written = (out / "atoms-8-warm.json").read_text()
    assert "host" not in written.lower()
    assert os.environ.get("READCON_BULK_PATH") in (None, "")
    rounds: dict[int, list[str]] = {}
    leads: dict[int, set[str]] = {}
    for line in captured.splitlines():
        if not line.startswith("sample "):
            continue
        fields = dict(part.split("=", 1) for part in line.split() if "=" in part)
        index = int(fields["i"])
        rounds.setdefault(index, []).append(fields["arm"])
        leads.setdefault(index, set()).add(fields["lead"])
    assert sorted(rounds) == [0, 1]
    for index, arms in rounds.items():
        order = fair.lead_order(index)
        assert tuple(arms) == order
        assert leads[index] == {order[0]}
    assert leads[0] != leads[1]


def test_frame_index_set_is_checked_when_energy_is_absent(tmp_path):
    text, records = fair.build_text_records(1, 2)
    text = re.sub(r'"energy":-?[0-9.eE+-]+,', "", text, count=1)
    records[0]["energy"] = None
    db = ConCorpus(str(tmp_path / "corpus"))
    db.append_trajectory_str(1, text, source="t.con")
    assert db.recook_all() == 1
    got = db.read_arrays(1)
    assert list(got["energy_set"]) == [False]
    fair.check_materialized(got, records)
    got["energy_set"] = [True]
    with pytest.raises(AssertionError, match="energy unexpected"):
        fair.check_materialized(got, records)
    got["energy_set"] = [False]
    got["frame_index_set"] = [False]
    with pytest.raises(AssertionError, match="frame_index_set"):
        fair.check_materialized(got, records)
    got["frame_index_set"] = [True]
    got["frame_index"] = [99]
    with pytest.raises(AssertionError, match="frame_index"):
        fair.check_materialized(got, records)
    got["frame_index"] = [0]
    got["pbc"] = [(False, False, False)]
    with pytest.raises(AssertionError, match="pbc"):
        fair.check_materialized(got, records)
    got["pbc"] = [(True, True, False)]
    got["symbol_runs"] = [[("H", 2)]]
    with pytest.raises(AssertionError, match="symbols"):
        fair.check_materialized(got, records)


def test_cleared_frame_index_set_fails(tmp_path):
    text, records = fair.build_text_records(1, 2)
    assert records[0]["frame_index"] == 0
    db = ConCorpus(str(tmp_path / "corpus"))
    db.append_trajectory_str(1, text, source="t.con")
    assert db.recook_all() == 1
    got = db.read_arrays(1)
    assert list(got["frame_index_set"]) == [True]
    assert int(got["frame_index"][0]) == 0
    fair.check_materialized(got, records)
    got["frame_index_set"] = [False]
    with pytest.raises(AssertionError, match="frame_index_set"):
        fair.check_materialized(got, records)


def test_timed_reads_skip_full_split_and_cooked_decode(tmp_path, monkeypatch):
    timed = {"on": False}
    counts = {
        "cooked": 0,
        "groups": 0,
        "timed_cooked": 0,
        "timed_groups": 0,
        "check": 0,
        "timed_check": 0,
    }
    real_cooked = ConCorpus.has_valid_cooked_soa

    def cooked(self, *args, **kwargs):
        counts["cooked"] += 1
        if timed["on"]:
            counts["timed_cooked"] += 1
        return real_cooked(self, *args, **kwargs)

    real_groups = fair.type_group_counts

    def groups(text):
        counts["groups"] += 1
        if timed["on"]:
            counts["timed_groups"] += 1
        return real_groups(text)

    real_sample = fair.sample_operation

    def sample(run, teardown=None, span=fair.SAMPLE_S):
        def clocked():
            timed["on"] = True
            try:
                run()
            finally:
                timed["on"] = False

        return real_sample(clocked, teardown, span=span)

    real_check = fair.check_materialized

    def checking(got, records):
        counts["check"] += 1
        if timed["on"]:
            counts["timed_check"] += 1
        return real_check(got, records)

    monkeypatch.setattr(ConCorpus, "has_valid_cooked_soa", cooked)
    monkeypatch.setattr(fair, "type_group_counts", groups)
    monkeypatch.setattr(fair, "sample_operation", sample)
    monkeypatch.setattr(fair, "check_materialized", checking)
    fair.warm_bulk_read(n_atoms=4, n_frames=1, n_samples=1, span_s=0.0)
    assert counts["timed_cooked"] == 0
    assert counts["timed_groups"] == 0
    assert counts["timed_check"] == 0
    assert counts["check"] >= 1
    assert counts["cooked"] >= 2
