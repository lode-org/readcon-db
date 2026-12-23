"""In-memory CON text and frame ingest (no temp file)."""

import json
from pathlib import Path

from readcon_db import ConCorpus, unit_conversion_factor

FIXTURE = Path(__file__).resolve().parents[2] / "resources" / "test"
NATURAL_TIME = "(amu*angstrom^2/eV)^0.5"
# Patch of the CON 4.0 specification text that readcon 0.27.3 writes to.
SPEC_PATCH = 6


def test_append_trajectory_str(tmp_path):
    text = (FIXTURE / "tiny_cuh2.con").read_text()
    db = ConCorpus(str(tmp_path / "corpus"))
    n = db.append_trajectory_str(1, text, source="tiny_cuh2.con")
    assert n >= 1
    keys = db.select(traj_id=1)
    assert len(keys) == n


def test_extend_trajectory_str(tmp_path):
    head = (FIXTURE / "highprec_a.con").read_text()
    tail = (FIXTURE / "highprec_b.con").read_text()
    db = ConCorpus(str(tmp_path / "corpus"))
    assert db.append_trajectory_str(1, head, source="run.con") == 1
    assert db.extend_trajectory_str(1, tail, source="run.con") == 2
    assert db.get_frame_text(1, 0) == head
    assert db.get_frame_text(1, 1) == tail
    assert db.frame_hash(1, 0) == ConCorpus.hash_con_text(head)
    assert db.frame_hash(1, 1) == ConCorpus.hash_con_text(tail)
    assert len(db.select(traj_id=1)) == 2


def test_append_trajectory_frames(tmp_path):
    import readcon

    frames = readcon.read_con(str(FIXTURE / "tiny_cuh2.con"))
    db = ConCorpus(str(tmp_path / "corpus"))
    n = db.append_trajectory_frames(1, frames, source="tiny_cuh2")
    assert n == len(frames)
    keys = db.select(traj_id=1)
    assert len(keys) == n


def test_append_trajectory_frames_stores_round_trip_text(tmp_path):
    import readcon

    pair = (FIXTURE / "highprec_a.con").read_text()
    pair += (FIXTURE / "highprec_b.con").read_text()
    frames = readcon.read_con_string(pair * 35)
    assert len(frames) == 70
    db = ConCorpus(str(tmp_path / "corpus"))
    assert db.append_trajectory_frames(1, frames, source="highprec") == 70
    for idx in (0, 1, 64, 69):
        stored = db.get_frame_text(1, idx)
        assert stored == readcon.write_con_string(frames, start=idx, stop=idx + 1)
        assert db.frame_hash(1, idx) == ConCorpus.hash_con_text(stored)
        got = readcon.read_con_string(stored)[0]
        want = frames[idx]
        assert tuple(got.cell) == tuple(want.cell)
        assert [(a.x, a.y, a.z, a.mass) for a in got.atoms] == [
            (a.x, a.y, a.z, a.mass) for a in want.atoms
        ]
    head = db.get_frame_text(1, 64)
    assert "21.702000987654323" in head
    assert "1.23456789e-9" in head


def _written(tmp_path, frames):
    import readcon

    db = ConCorpus(str(tmp_path / "corpus"))
    n = db.append_trajectory_frames(1, frames, source="time-units")
    assert n == len(frames)
    text = db.get_frame_text(1, 0)
    header = json.loads(text.splitlines()[1])
    # get_frame returns positions only. The stored CON text is the frame.
    back = readcon.read_con_string(text)[0]
    return header, text, back


def _component_rows(text, title):
    rows = []
    lines = text.splitlines()
    i = 0
    while i < len(lines):
        if lines[i].startswith(title):
            i += 1
            while i < len(lines):
                parts = lines[i].split()
                if len(parts) < 3:
                    break
                try:
                    row = (float(parts[0]), float(parts[1]), float(parts[2]))
                except ValueError:
                    break
                rows.append(row)
                i += 1
            continue
        i += 1
    return rows


def _velocities(frame):
    return [(atom.vx, atom.vy, atom.vz) for atom in frame.atoms]


def test_pre31_velocities_with_fs_clock(tmp_path):
    import readcon

    frame = readcon.read_con(str(FIXTURE / "tiny_cuh2.convel"))[0]
    assert frame.spec_version < 3
    frame.set_time(12.5)
    frame.set_timestep(1.25)
    original = _velocities(frame)
    header, text, back = _written(tmp_path, [frame])
    assert header["con_spec_version"] == frame.spec_version
    assert "con_spec_patch" not in header
    assert header["time"] == 12.5
    assert header["timestep"] == 1.25
    assert "velocities" in header["sections"]
    assert _component_rows(text, "Velocities of Component") == original
    assert _velocities(back) == original
    assert back.time == 12.5
    assert back.timestep == 1.25


def test_pre31_clock_without_velocities(tmp_path):
    import readcon

    frame = readcon.read_con(str(FIXTURE / "tiny_cuh2.con"))[0]
    assert frame.spec_version < 3
    assert not frame.has_velocities
    frame.set_time(12.5)
    frame.set_timestep(1.25)
    header, text, back = _written(tmp_path, [frame])
    assert header["con_spec_version"] == frame.spec_version
    assert "con_spec_minor" not in header
    assert "con_spec_patch" not in header
    assert header["time"] == 12.5
    assert header["timestep"] == 1.25
    assert "velocities" not in header.get("sections", [])
    assert _component_rows(text, "Velocities of Component") == []
    assert back.time == 12.5
    assert back.timestep == 1.25
    assert not back.has_velocities


def test_pre31_velocities_without_clock(tmp_path):
    import readcon

    frame = readcon.read_con(str(FIXTURE / "tiny_cuh2.convel"))[0]
    assert frame.spec_version < 3
    assert frame.time is None
    original = _velocities(frame)
    header, text, back = _written(tmp_path, [frame])
    assert header["con_spec_version"] == 4
    assert header["con_spec_minor"] == 0
    assert header["con_spec_patch"] == SPEC_PATCH
    # Major 4 writes the symbol spelling of the natural unit.
    assert header["units"]["time"] == "(u*Å^2/eV)^0.5"
    assert "time" not in header
    assert "timestep" not in header
    assert "velocities" in header["sections"]
    assert _component_rows(text, "Velocities of Component") == original
    assert _velocities(back) == original


def test_v31_time_unit_round_trip(tmp_path):
    import readcon

    src = readcon.read_con(str(FIXTURE / "tiny_cuh2.con"))[0]
    atom = readcon.Atom(
        "Cu",
        1.0,
        2.0,
        3.0,
        atom_id=1,
        mass=63.546,
        vx=0.25,
        vy=-0.5,
        vz=1.5,
    )
    frame = readcon.ConFrame(
        list(src.cell),
        list(src.angles),
        [atom],
        prebox_header=list(src.prebox_header),
        postbox_header=list(src.postbox_header),
        metadata={
            "con_spec_minor": 1,
            "time": 12.5,
            "timestep": 1.25,
            "units": {
                "length": "angstrom",
                "energy": "eV",
                "mass": "amu",
                "time": "ps",
            },
        },
    )
    assert frame.spec_version == 4
    header, text, back = _written(tmp_path, [frame])
    assert header["con_spec_version"] == 4
    assert header["con_spec_minor"] == 1
    assert header["con_spec_patch"] == SPEC_PATCH
    assert header["units"]["time"] == "ps"
    assert header["time"] == 12.5
    assert header["timestep"] == 1.25
    assert "velocities" in header["sections"]
    expected = [(0.25, -0.5, 1.5)]
    assert _component_rows(text, "Velocities of Component") == expected
    assert _velocities(back) == expected
    assert back.time == 12.5
    assert back.timestep == 1.25


def _header_line(spec):
    lines = (FIXTURE / "tiny_cuh2.convel").read_text().splitlines()
    lines[1] = spec
    return "\n".join(lines) + "\n"


def _append_read_con(tmp_path, text):
    import readcon

    path = tmp_path / "direct.con"
    path.write_text(text)
    frames = readcon.read_con(str(path))
    assert type(frames).__name__ == "ConFrameList"
    assert not isinstance(frames, (list, tuple))
    original = _velocities(readcon.read_con(str(path))[0])
    db = ConCorpus(str(tmp_path / "corpus"))
    assert db.append_trajectory_frames(1, frames, source="direct") == len(frames)
    stored = db.get_frame_text(1, 0)
    header = json.loads(stored.splitlines()[1])
    back = readcon.read_con_string(stored)[0]
    return header, stored, back, original


def test_direct_read_con_pre31_clock_with_velocities(tmp_path):
    text = _header_line('{"con_spec_version":2,"time":12.5,"timestep":1.25}')
    header, text_out, back, original = _append_read_con(tmp_path, text)
    assert header["con_spec_version"] == 2
    assert "con_spec_patch" not in header
    assert header["time"] == 12.5
    assert header["timestep"] == 1.25
    assert "velocities" in header["sections"]
    assert _component_rows(text_out, "Velocities of Component") == original
    assert _velocities(back) == original
    assert back.time == 12.5
    assert back.timestep == 1.25


def test_direct_read_con_v31_clock_and_velocities(tmp_path):
    text = _header_line(
        '{"con_spec_version":3,"con_spec_minor":1,"time":12.5,"timestep":1.25,'
        '"units":{"length":"angstrom","energy":"eV","mass":"amu","time":"ps"}}'
    )
    header, text_out, back, original = _append_read_con(tmp_path, text)
    # The stamp hides the ps label. The stored clock is the natural unit,
    # so export returns the caller's 12.5 ps and 1.25 ps.
    factor = unit_conversion_factor("ps", NATURAL_TIME)
    assert header["con_spec_version"] == 3
    assert header["con_spec_minor"] == 1
    assert header["units"]["time"] == NATURAL_TIME
    assert abs(header["time"] - 12.5 * factor) < 1e-8
    assert abs(header["timestep"] - 1.25 * factor) < 1e-8
    assert "velocities" in header["sections"]
    assert _component_rows(text_out, "Velocities of Component") == original
    assert _velocities(back) == original
    assert abs(back.time - 12.5 * factor) < 1e-8
    assert abs(back.timestep - 1.25 * factor) < 1e-8
    db = ConCorpus(str(tmp_path / "corpus"))
    out = tmp_path / "clock.h5"
    db.export_h5md(1, str(out))
    import h5py

    with h5py.File(out, "r") as f:
        exported = float(f["particles/all/position/time"][0])
    assert abs(exported - 12.5) < 1e-8


_PS = '{"length":"angstrom","energy":"eV","mass":"amu","time":"ps"}'
_FS = '{"length":"angstrom","energy":"eV","mass":"amu","time":"fs"}'
_NATURAL_PS = 12.5 * unit_conversion_factor(NATURAL_TIME, "ps")


def _spec_line(fixture, spec):
    lines = (FIXTURE / fixture).read_text().splitlines()
    lines[1] = spec
    return "\n".join(lines) + "\n"


def _h5_time(db, dest):
    import h5py

    db.export_h5md(1, str(dest))
    with h5py.File(dest, "r") as handle:
        return float(handle["particles/all/position/time"][0])


def _stored_clock(db, dest):
    import readcon

    text = db.get_frame_text(1, 0)
    header = json.loads(text.splitlines()[1])
    back = readcon.read_con_string(text)[0]
    vx = back.atoms[0].vx if back.has_velocities else None
    return header, vx, _h5_time(db, dest)


def _three_paths(tmp_path, text):
    import readcon

    found = {}
    db = ConCorpus(str(tmp_path / "str"))
    db.append_trajectory_str(1, text, source="str")
    found["str"] = _stored_clock(db, tmp_path / "str.h5")

    listed = list(readcon.read_con_string(text))
    db = ConCorpus(str(tmp_path / "list"))
    db.append_trajectory_frames(1, listed, source="list")
    found["list"] = _stored_clock(db, tmp_path / "list.h5")

    path = tmp_path / "direct.con"
    path.write_text(text)
    read = readcon.read_con(str(path))
    assert type(read).__name__ == "ConFrameList"
    db = ConCorpus(str(tmp_path / "read"))
    db.append_trajectory_frames(1, read, source="read")
    found["read"] = _stored_clock(db, tmp_path / "read.h5")
    return found


def _assert_natural_clock(found, spec, minor, vx):
    times = []
    for name, (header, got_vx, exported) in found.items():
        assert header["con_spec_version"] == spec, name
        if minor is None:
            assert "con_spec_minor" not in header, name
        else:
            assert header["con_spec_minor"] == minor, name
        assert "con_spec_patch" not in header, name
        assert header["time"] == 12.5, name
        if vx is None:
            assert got_vx is None, name
        else:
            assert abs(got_vx - vx) < 1e-15, (name, got_vx)
        assert abs(exported - _NATURAL_PS) < 1e-9, (name, exported)
        assert abs(exported - 0.0125) > 1e-6, name
        assert abs(exported - 12.5) > 1e-6, name
        times.append(exported)
    assert max(times) - min(times) < 1e-12


def test_v2_clock_without_units_agrees(tmp_path):
    text = _spec_line(
        "tiny_cuh2.convel", '{"con_spec_version":2,"time":12.5,"timestep":1.25}'
    )
    _assert_natural_clock(_three_paths(tmp_path, text), 2, None, 0.001234)


def test_v2_ps_clock_stays_natural(tmp_path):
    text = _spec_line(
        "tiny_cuh2.convel",
        '{"con_spec_version":2,"time":12.5,"timestep":1.25,"units":%s}' % _PS,
    )
    _assert_natural_clock(_three_paths(tmp_path, text), 2, None, 0.001234)


def test_major3_minor0_ps_clock_stays_natural(tmp_path):
    text = _spec_line(
        "tiny_cuh2.convel",
        '{"con_spec_version":3,"con_spec_minor":0,"time":12.5,"timestep":1.25,"units":%s}'
        % _PS,
    )
    _assert_natural_clock(_three_paths(tmp_path, text), 3, 0, 0.001234)


def test_major3_ps_clock_without_minor_stays_natural(tmp_path):
    text = _spec_line(
        "tiny_cuh2.convel",
        '{"con_spec_version":3,"time":12.5,"timestep":1.25,"units":%s}' % _PS,
    )
    _assert_natural_clock(_three_paths(tmp_path, text), 3, None, 0.001234)


def test_fs_clock_is_not_promoted(tmp_path):
    for name in ("spec2", "major3", "bare"):
        (tmp_path / name).mkdir()
    spec2 = _spec_line(
        "tiny_cuh2.convel",
        '{"con_spec_version":2,"time":12.5,"timestep":1.25,"units":%s}' % _FS,
    )
    _assert_natural_clock(_three_paths(tmp_path / "spec2", spec2), 2, None, 0.001234)
    major3 = _spec_line(
        "tiny_cuh2.convel",
        '{"con_spec_version":3,"time":12.5,"timestep":1.25,"units":%s}' % _FS,
    )
    _assert_natural_clock(_three_paths(tmp_path / "major3", major3), 3, None, 0.001234)
    bare = _spec_line(
        "tiny_cuh2.con",
        '{"con_spec_version":2,"time":12.5,"timestep":1.25,"units":%s}' % _FS,
    )
    _assert_natural_clock(_three_paths(tmp_path / "bare", bare), 2, None, None)


def test_v31_ps_clock_without_velocities_agrees(tmp_path):
    import readcon

    text = _spec_line(
        "tiny_cuh2.con",
        '{"con_spec_version":3,"con_spec_minor":1,"time":12.5,"timestep":1.25,"units":%s}'
        % _PS,
    )
    listed = list(readcon.read_con_string(text))
    db = ConCorpus(str(tmp_path / "list"))
    db.append_trajectory_frames(1, listed, source="list")
    list_header, list_vx, list_time = _stored_clock(db, tmp_path / "list.h5")

    path = tmp_path / "direct.con"
    path.write_text(text)
    read = readcon.read_con(str(path))
    assert type(read).__name__ == "ConFrameList"
    db = ConCorpus(str(tmp_path / "read"))
    db.append_trajectory_frames(1, read, source="read")
    read_header, read_vx, read_time = _stored_clock(db, tmp_path / "read.h5")

    for name, header, vx, exported in (
        ("list", list_header, list_vx, list_time),
        ("read", read_header, read_vx, read_time),
    ):
        assert header["con_spec_version"] == 3, name
        assert header["con_spec_minor"] == 1, name
        assert header["units"]["time"] == NATURAL_TIME, name
        assert vx is None, name
        assert abs(exported - 12.5) < 1e-8, (name, exported)
    assert abs(list_time - read_time) < 1e-12


def _h5_times(db, dest):
    import h5py

    db.export_h5md(1, str(dest))
    with h5py.File(dest, "r") as handle:
        return [float(t) for t in handle["particles/all/position/time"][:]]


def test_v31_ps_clock_without_velocities_reingest_idempotent(tmp_path):
    import readcon

    text = _spec_line(
        "tiny_cuh2.con",
        '{"con_spec_version":3,"con_spec_minor":1,"time":12.5,"timestep":1.25,"units":%s}'
        % _PS,
    )
    path = tmp_path / "src.con"
    path.write_text(text)

    for mode in ("list", "read"):
        sub = tmp_path / mode
        sub.mkdir()
        db1 = ConCorpus(str(sub / "first"))
        if mode == "list":
            frames = list(readcon.read_con_string(text))
        else:
            frames = readcon.read_con(str(path))
            assert type(frames).__name__ == "ConFrameList"
        db1.append_trajectory_frames(1, frames, source=mode)
        stored = db1.get_frame_text(1, 0)
        header = json.loads(stored.splitlines()[1])
        assert header["con_spec_version"] == 3, mode
        assert header["con_spec_minor"] == 1, mode
        assert header["units"]["time"] == NATURAL_TIME, (mode, header["units"])
        t1 = _h5_time(db1, sub / "first.h5")
        assert abs(t1 - 12.5) < 1e-8, (mode, t1)

        re_found = _three_paths(sub / "reingest", stored)
        for re_mode, (re_header, re_vx, re_time) in re_found.items():
            assert re_header["con_spec_version"] == 3, (mode, re_mode)
            assert re_header["con_spec_minor"] == 1, (mode, re_mode)
            assert re_header["units"]["time"] == NATURAL_TIME, (mode, re_mode)
            assert re_vx is None, (mode, re_mode)
            assert abs(re_time - 12.5) < 1e-8, (mode, re_mode, re_time)


def test_read_con_major4_then_spec2_fs_clock_only_chunk(tmp_path):
    import readcon

    v4_ps = _spec_line(
        "tiny_cuh2.convel",
        '{"con_spec_version":4,"time":3.0,"timestep":0.5,"sections":["velocities"],"units":%s}'
        % _PS,
    )
    v2_fs_bare = _spec_line(
        "tiny_cuh2.con",
        '{"con_spec_version":2,"time":12.5,"timestep":1.25,"units":%s}' % _FS,
    )
    v2_ps_bare = _spec_line(
        "tiny_cuh2.con",
        '{"con_spec_version":2,"time":12.5,"timestep":1.25,"units":%s}' % _PS,
    )
    text = v4_ps + v2_fs_bare + v2_ps_bare
    path = tmp_path / "mixed_chunk.con"
    path.write_text(text)

    dbs = {}
    db_str = ConCorpus(str(tmp_path / "str"))
    db_str.append_trajectory_str(1, text, source="str")
    dbs["str"] = db_str

    db_list = ConCorpus(str(tmp_path / "list"))
    db_list.append_trajectory_frames(
        1, list(readcon.read_con_string(text)), source="list"
    )
    dbs["list"] = db_list

    read = readcon.read_con(str(path))
    assert type(read).__name__ == "ConFrameList"
    db_read = ConCorpus(str(tmp_path / "read"))
    db_read.append_trajectory_frames(1, read, source="read")
    dbs["read"] = db_read

    expected = [3.0, _NATURAL_PS, _NATURAL_PS]
    for mode, db in dbs.items():
        times = _h5_times(db, tmp_path / f"{mode}.h5")
        assert len(times) == 3, mode
        for idx, want in enumerate(expected):
            assert abs(times[idx] - want) < 1e-9, (mode, idx, times[idx], want)
        h0 = json.loads(db.get_frame_text(1, 0).splitlines()[1])
        h1 = json.loads(db.get_frame_text(1, 1).splitlines()[1])
        h2 = json.loads(db.get_frame_text(1, 2).splitlines()[1])
        assert h0["con_spec_version"] == 4, mode
        assert h1["con_spec_version"] == 2, (mode, h1)
        assert "con_spec_minor" not in h1 and "con_spec_patch" not in h1, (mode, h1)
        assert h2["con_spec_version"] == 2, (mode, h2)
        assert "con_spec_minor" not in h2 and "con_spec_patch" not in h2, (mode, h2)


def test_clock_round_trip_idempotence(tmp_path):
    import readcon

    cases = [
        (
            "v2_ps_vel",
            _spec_line(
                "tiny_cuh2.convel",
                '{"con_spec_version":2,"time":12.5,"timestep":1.25,"units":%s}' % _PS,
            ),
            _NATURAL_PS,
        ),
        (
            "v2_ps_bare",
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":2,"time":12.5,"timestep":1.25,"units":%s}' % _PS,
            ),
            _NATURAL_PS,
        ),
        (
            "v2_fs_vel",
            _spec_line(
                "tiny_cuh2.convel",
                '{"con_spec_version":2,"time":12.5,"timestep":1.25,"units":%s}' % _FS,
            ),
            _NATURAL_PS,
        ),
        (
            "v2_fs_bare",
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":2,"time":12.5,"timestep":1.25,"units":%s}' % _FS,
            ),
            _NATURAL_PS,
        ),
        (
            "v30_ps_vel",
            _spec_line(
                "tiny_cuh2.convel",
                '{"con_spec_version":3,"con_spec_minor":0,"time":12.5,"timestep":1.25,"units":%s}'
                % _PS,
            ),
            _NATURAL_PS,
        ),
        (
            "v30_fs_bare",
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":3,"con_spec_minor":0,"time":12.5,"timestep":1.25,"units":%s}'
                % _FS,
            ),
            _NATURAL_PS,
        ),
        (
            "v31_ps_vel",
            _spec_line(
                "tiny_cuh2.convel",
                '{"con_spec_version":3,"con_spec_minor":1,"time":12.5,"timestep":1.25,"units":%s}'
                % _PS,
            ),
            12.5,
        ),
        (
            "v31_ps_bare",
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":3,"con_spec_minor":1,"time":12.5,"timestep":1.25,"units":%s}'
                % _PS,
            ),
            12.5,
        ),
        (
            "v31_fs_bare",
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":3,"con_spec_minor":1,"time":12.5,"timestep":1.25,"units":%s}'
                % _FS,
            ),
            0.0125,
        ),
        (
            "v31_notime_bare",
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":3,"con_spec_minor":1,"time":12.5,"timestep":1.25,'
                '"units":{"length":"angstrom","energy":"eV"}}',
            ),
            _NATURAL_PS,
        ),
        (
            "v4_ps_vel",
            _spec_line(
                "tiny_cuh2.convel",
                '{"con_spec_version":4,"time":12.5,"timestep":1.25,"sections":["velocities"],"units":%s}'
                % _PS,
            ),
            12.5,
        ),
        (
            "v4_ps_bare",
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":4,"time":12.5,"timestep":1.25,"units":%s}' % _PS,
            ),
            12.5,
        ),
        (
            "v4_fs_vel",
            _spec_line(
                "tiny_cuh2.convel",
                '{"con_spec_version":4,"time":12.5,"timestep":1.25,"sections":["velocities"],"units":%s}'
                % _FS,
            ),
            0.0125,
        ),
        (
            "v4_fs_bare",
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":4,"time":12.5,"timestep":1.25,"units":%s}' % _FS,
            ),
            0.0125,
        ),
    ]

    for label, text, expected_ps in cases:
        case_dir = tmp_path / label
        case_dir.mkdir()
        src_path = case_dir / "src.con"
        src_path.write_text(text)
        for mode in ("list", "read"):
            sub = case_dir / mode
            sub.mkdir()
            db1 = ConCorpus(str(sub / "pass1"))
            if mode == "list":
                frames = list(readcon.read_con_string(text))
            else:
                frames = readcon.read_con(str(src_path))
                assert type(frames).__name__ == "ConFrameList"
            db1.append_trajectory_frames(1, frames, source=mode)
            t1 = _h5_time(db1, sub / "pass1.h5")
            assert abs(t1 - expected_ps) < 1e-8, (label, mode, t1, expected_ps)

            stored = db1.get_frame_text(1, 0)
            re_found = _three_paths(sub / "pass2", stored)
            for re_mode, (_h, _vx, t2) in re_found.items():
                assert abs(t2 - t1) < 1e-8, (label, mode, re_mode, t1, t2)


def test_mixed_spec_multiframe_three_paths_agree(tmp_path):
    import readcon

    frames_spec = [
        (
            _spec_line(
                "tiny_cuh2.convel",
                '{"con_spec_version":4,"time":3.0,"timestep":0.5,"sections":["velocities"],"units":%s}'
                % _PS,
            ),
            4,
            3.0,
        ),
        (
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":2,"time":12.5,"timestep":1.25,"units":%s}' % _FS,
            ),
            2,
            _NATURAL_PS,
        ),
        (
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":2,"time":12.5,"timestep":1.25,"units":%s}' % _PS,
            ),
            2,
            _NATURAL_PS,
        ),
        (
            _spec_line(
                "tiny_cuh2.convel",
                '{"con_spec_version":2,"time":12.5,"timestep":1.25,"units":%s}' % _FS,
            ),
            2,
            _NATURAL_PS,
        ),
        (
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":2,"time":12.5,"timestep":1.25}',
            ),
            2,
            _NATURAL_PS,
        ),
        (
            _spec_line(
                "tiny_cuh2.convel",
                '{"con_spec_version":3,"con_spec_minor":0,"time":12.5,"timestep":1.25,"units":%s}'
                % _PS,
            ),
            3,
            _NATURAL_PS,
        ),
        (
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":3,"time":12.5,"timestep":1.25,"units":%s}' % _FS,
            ),
            3,
            _NATURAL_PS,
        ),
        (
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":4,"time":12.5,"timestep":1.25,"units":%s}' % _FS,
            ),
            4,
            0.0125,
        ),
        (
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":3,"con_spec_minor":1,"time":12.5,"timestep":1.25,'
                '"units":{"length":"angstrom","energy":"eV"}}',
            ),
            3,
            _NATURAL_PS,
        ),
        (
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":4,"time":7.5,"timestep":0.5,"units":%s}' % _PS,
            ),
            4,
            7.5,
        ),
    ]
    # Pad chunk 0 to 64 frames, then add a second chunk starting with major 4
    # followed by a spec-2 fs clock-only frame so both intra-chunk and
    # cross-chunk boundaries are covered.
    filler = _spec_line(
        "tiny_cuh2.con",
        '{"con_spec_version":4,"time":5.0,"timestep":0.5,"units":%s}' % _PS,
    )
    while len(frames_spec) < 64:
        frames_spec.append((filler, 4, 5.0))
    frames_spec.append(
        (
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":4,"time":10.0,"timestep":0.5,"units":%s}' % _PS,
            ),
            4,
            10.0,
        )
    )
    frames_spec.append(
        (
            _spec_line(
                "tiny_cuh2.con",
                '{"con_spec_version":2,"time":12.5,"timestep":1.25,"units":%s}' % _FS,
            ),
            2,
            _NATURAL_PS,
        )
    )

    text = "".join(t for t, _, _ in frames_spec)
    path = tmp_path / "mixed_66.con"
    path.write_text(text)

    dbs = {}
    db_str = ConCorpus(str(tmp_path / "str"))
    assert db_str.append_trajectory_str(1, text, source="str") == len(frames_spec)
    dbs["str"] = db_str

    db_list = ConCorpus(str(tmp_path / "list"))
    assert db_list.append_trajectory_frames(
        1, list(readcon.read_con_string(text)), source="list"
    ) == len(frames_spec)
    dbs["list"] = db_list

    read = readcon.read_con(str(path))
    assert type(read).__name__ == "ConFrameList"
    db_read = ConCorpus(str(tmp_path / "read"))
    assert db_read.append_trajectory_frames(1, read, source="read") == len(frames_spec)
    dbs["read"] = db_read

    all_times = {
        mode: _h5_times(db, tmp_path / f"{mode}.h5") for mode, db in dbs.items()
    }
    for idx, (_t, want_spec, want_ps) in enumerate(frames_spec):
        for mode, db in dbs.items():
            header = json.loads(db.get_frame_text(1, idx).splitlines()[1])
            assert header["con_spec_version"] == want_spec, (mode, idx, header)
            got = all_times[mode][idx]
            assert abs(got - want_ps) < 1e-9, (mode, idx, got, want_ps)
        assert abs(all_times["str"][idx] - all_times["list"][idx]) < 1e-12, idx
        assert abs(all_times["list"][idx] - all_times["read"][idx]) < 1e-12, idx
