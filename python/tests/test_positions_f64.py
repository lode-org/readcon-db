"""positions_f64 matches per-atom x, y, and z."""

from pathlib import Path

import numpy as np
from readcon_db import ConCorpus

FIXTURE = Path(__file__).resolve().parents[2] / "resources" / "test"


def test_positions_f64_matches_stored_atom_coordinates(tmp_path):
    db = ConCorpus(str(tmp_path / "corpus"))
    db.append_trajectory(1, str(FIXTURE / "tiny_cuh2.con"))
    got = np.asarray(db.positions_f64(1, 0))
    frame = db.get_frame(1, 0)
    assert got.dtype == np.float64
    assert got.shape == (len(frame), 3)
    assert got.flags.c_contiguous
    assert got.flags.writeable
    for i in range(len(frame)):
        atom = frame.atoms[i]
        assert got[i, 0] == atom.x
        assert got[i, 1] == atom.y
        assert got[i, 2] == atom.z
    db.cook_frame(1, 0)
    cooked = np.asarray(db.positions_f64(1, 0))
    assert cooked.tobytes() == got.tobytes()
