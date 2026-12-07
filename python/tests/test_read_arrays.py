"""read_arrays positions, symbols, and cell match get_frame."""

from pathlib import Path

import numpy as np
from readcon_db import ConCorpus

FIXTURE = Path(__file__).resolve().parents[2] / "resources" / "test"


def _symbols(runs):
    out = []
    for name, count in runs:
        out.extend([name] * int(count))
    return out


def _matches_frame(got, frame):
    pos = np.asarray(got["positions"])
    assert pos.dtype == np.float64
    assert pos.shape == (1, len(frame), 3)
    assert pos.flags.c_contiguous
    assert pos.flags.writeable
    for i in range(len(frame)):
        atom = frame.atoms[i]
        assert pos[0, i, 0] == atom.x
        assert pos[0, i, 1] == atom.y
        assert pos[0, i, 2] == atom.z
    assert _symbols(got["symbol_runs"][0]) == [frame.atoms[i].symbol for i in range(len(frame))]
    cell = np.asarray(got["cell"])
    assert cell.shape == (1, 3, 3)
    assert cell.dtype == np.float64
    assert cell.flags.c_contiguous
    assert np.array_equal(np.diag(cell[0]), np.asarray(frame.cell, dtype=np.float64))


def test_read_arrays_matches_get_frame_cooked_and_uncooked(tmp_path):
    db = ConCorpus(str(tmp_path / "corpus"))
    db.append_trajectory(1, str(FIXTURE / "tiny_cuh2.con"))
    db.append_trajectory(2, str(FIXTURE / "tiny_cuh2_vel_forces.con"))

    assert db.has_valid_cooked_soa(1, 0) is False
    plain = db.get_frame(1, 0)
    _matches_frame(db.read_arrays(1, 0), plain)
    whole = db.read_arrays(1)
    assert np.array_equal(whole["positions"], db.read_arrays(1, frame_idx=0)["positions"])
    spanned = db.read_arrays(1, index_min=0, index_max=0)
    assert np.array_equal(spanned["positions"], whole["positions"])
    assert spanned["symbol_runs"] == whole["symbol_runs"]

    db.cook_frame(1, 0)
    db.cook_frame(2, 0)
    assert db.has_valid_cooked_soa(1, 0) is True
    _matches_frame(db.read_arrays(1, 0), plain)
    moving = db.get_frame(2, 0)
    cooked_moving = db.read_arrays(2, frame_idx=0)
    _matches_frame(cooked_moving, moving)
    assert cooked_moving["forces"] is not None
    assert bool(cooked_moving["velocities_set"]) is True
    assert bool(cooked_moving["energy_set"][0]) is True
    assert float(cooked_moving["energy"][0]) == -42.5
    index = np.asarray(cooked_moving["frame_index"])
    assert index.dtype == np.uint64
    assert int(index[0]) == 0
