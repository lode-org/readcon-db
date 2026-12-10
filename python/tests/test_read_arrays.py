"""read_arrays positions, symbols, and cell match get_frame."""

from pathlib import Path

import numpy as np
import pytest
import readcon
from readcon_db import ConCorpus

FIXTURE = Path(__file__).resolve().parents[2] / "resources" / "test"


def _symbols(runs):
    out = []
    for name, count in runs:
        out.extend([name] * int(count))
    return out


def _cell_matrix(db, traj_id, frame_idx):
    text = db.get_frame_text(traj_id, frame_idx)
    return readcon.read_con_string(text)[0].cell_matrix


def _matches_frame(got, frame, cell_matrix):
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
    assert _symbols(got["symbol_runs"][0]) == [
        frame.atoms[i].symbol for i in range(len(frame))
    ]
    cell = np.asarray(got["cell"])
    assert cell.shape == (1, 3, 3)
    assert cell.dtype == np.float64
    assert cell.flags.c_contiguous
    assert np.array_equal(cell[0], np.asarray(cell_matrix, dtype=np.float64))


def test_read_arrays_matches_get_frame_cooked_and_uncooked(tmp_path):
    db = ConCorpus(str(tmp_path / "corpus"))
    db.append_trajectory(1, str(FIXTURE / "tiny_cuh2.con"))
    db.append_trajectory(2, str(FIXTURE / "tiny_cuh2_vel_forces.con"))

    assert db.has_valid_cooked_soa(1, 0) is False
    plain = db.get_frame(1, 0)
    plain_cell = _cell_matrix(db, 1, 0)
    _matches_frame(db.read_arrays(1, 0), plain, plain_cell)
    whole = db.read_arrays(1)
    assert np.array_equal(
        whole["positions"], db.read_arrays(1, frame_idx=0)["positions"]
    )
    spanned = db.read_arrays(1, index_min=0, index_max=0)
    assert np.array_equal(spanned["positions"], whole["positions"])
    assert spanned["symbol_runs"] == whole["symbol_runs"]

    db.cook_frame(1, 0)
    db.cook_frame(2, 0)
    assert db.has_valid_cooked_soa(1, 0) is True
    _matches_frame(db.read_arrays(1, 0), plain, plain_cell)
    moving = db.get_frame(2, 0)
    cooked_moving = db.read_arrays(2, frame_idx=0)
    _matches_frame(cooked_moving, moving, _cell_matrix(db, 2, 0))
    assert cooked_moving["forces"] is not None
    assert bool(cooked_moving["velocities_set"]) is True
    assert bool(cooked_moving["energy_set"][0]) is True
    assert float(cooked_moving["energy"][0]) == -42.5
    index = np.asarray(cooked_moving["frame_index"])
    assert index.dtype == np.uint64
    assert int(index[0]) == 0


def test_read_arrays_edge_cases(tmp_path):
    db = ConCorpus(str(tmp_path / "edge"))
    empty = db.read_arrays(99)
    assert empty["n_frames"] == 0
    assert empty["n_atoms"] == 0
    assert empty["positions"].shape == (0, 0, 3)
    assert empty["forces"] is None
    assert empty["velocities"].shape == (0, 0, 3)
    assert empty["velocities_set"] is False
    assert empty["cell"].shape == (0, 3, 3)
    assert empty["frame_index"].dtype == np.uint64
    assert empty["symbol_runs"] == []

    with pytest.raises(RuntimeError):
        db.read_arrays(99, frame_idx=0)

    plain = (FIXTURE / "tiny_cuh2.con").read_text()
    forced = (FIXTURE / "tiny_cuh2_forces.con").read_text()
    vel_forced = (FIXTURE / "tiny_cuh2_vel_forces.con").read_text()
    sulfolene = (FIXTURE / "sulfolene.con").read_text()

    db.append_trajectory_str(1, plain, source="p.con")
    db.extend_trajectory_str(1, forced, source="f.con")
    db.extend_trajectory_str(1, vel_forced, source="vf.con")
    mixed = db.read_arrays(1)
    assert mixed["n_frames"] == 3
    assert mixed["forces"] is None
    assert mixed["velocities_set"] is False
    assert np.all(mixed["velocities"][0] == 0.0)
    assert np.all(mixed["velocities"][1] == 0.0)
    assert not np.all(mixed["velocities"][2] == 0.0)
    sub = db.read_arrays(1, index_min=1, index_max=2)
    assert sub["n_frames"] == 2
    assert sub["forces"] is not None
    assert np.array_equal(sub["positions"], mixed["positions"][1:3])
    inverted = db.read_arrays(1, index_min=2, index_max=1)
    assert inverted["n_frames"] == 0

    with pytest.raises(RuntimeError):
        db.read_arrays(1, frame_idx=0, index_min=0)

    db.append_trajectory_str(2, plain, source="p.con")
    db.extend_trajectory_str(2, sulfolene, source="s.con")
    with pytest.raises(RuntimeError):
        db.read_arrays(2)


def test_read_arrays_cell_is_the_full_matrix(tmp_path):
    text = (FIXTURE / "tiny_cuh2.con").read_text()
    lines = text.splitlines()
    lines[3] = "90.000000 80.000000 70.000000"
    sheared = "\n".join(lines) + ("\n" if text.endswith("\n") else "")
    db = ConCorpus(str(tmp_path / "cell"))
    db.append_trajectory_str(1, sheared, source="shear.con")
    frame = db.get_frame(1, 0)
    matrix = np.asarray(_cell_matrix(db, 1, 0), dtype=np.float64)
    off = matrix.copy()
    np.fill_diagonal(off, 0.0)
    assert np.any(off != 0.0)
    diagonal = np.diag(np.diag(matrix))
    assert not np.array_equal(matrix, diagonal)
    _matches_frame(db.read_arrays(1, 0), frame, matrix)
    db.cook_frame(1, 0)
    _matches_frame(db.read_arrays(1, 0), frame, matrix)
