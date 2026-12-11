#!/usr/bin/env python3
"""Column helpers and the warm readcon-db versus ASE bulk read.

Symbol runs follow the cooked column. One run per type group when every
atom in the group has that symbol, so two adjacent groups of the same
symbol stay two runs. Consecutive symbols merge only when the type
groups do not describe the atoms.

The warm row is one frame of 100,000 atoms. ``read_arrays``,
``positions_f64``, and ASE run serially. Each round samples every arm,
and the arm that leads the round rotates. One warmup of each arm is
discarded. The handles stay open. ``n`` is 12. The median is type 7.
A read shorter than 50 ms is repeated until the timed spans cover 50 ms,
and the sample is that mean. The 99% interval is a 100,000-draw bootstrap
of the type-7 median from ``numpy.random.default_rng(20261205)``,
percentile method ``linear``, from the 0.5 percentile to the 99.5
percentile. Each arm starts a new generator at that seed.

``RAYON_NUM_THREADS`` is 1 and the BLAS thread counts are 1. The script
stores the CON text, recooks, and prints ``recooked N frames``. That
recook is the same call as ``readcon-db recook-all <corpus>``.
``READCON_BULK_PATH`` selects ``read_arrays`` or ``positions_f64`` when
the caller does not name the arm. Cooked blobs stay in the file either way.

Reproduce the warm full read from the repository root:

    cargo build --release --locked --features python
    RAYON_NUM_THREADS=1 OMP_NUM_THREADS=1 OPENBLAS_NUM_THREADS=1 \\
        MKL_NUM_THREADS=1 NUMEXPR_NUM_THREADS=1 \\
        python examples/benchmarks/fair_ase_protocol.py --atoms 100000 --n 12

A small run is ``python examples/benchmarks/fair_ase_protocol.py --smoke``
(8 atoms, ``n`` 2, same span and bootstrap).
"""

from __future__ import annotations

import os

os.environ.setdefault("RAYON_NUM_THREADS", "1")
os.environ["OMP_NUM_THREADS"] = "1"
os.environ["OPENBLAS_NUM_THREADS"] = "1"
os.environ["MKL_NUM_THREADS"] = "1"
os.environ["NUMEXPR_NUM_THREADS"] = "1"

import argparse
import gc
import json
import math
import sqlite3
import struct
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

import numpy as np
import readcon
from ase import Atoms
from ase.calculators.singlepoint import SinglePointCalculator
from ase.db import connect
from ase.db.sqlite import SQLite3Database
from readcon_db import ConCorpus

WARMUP = 1
N_SAMPLES = 12
SAMPLE_S = 0.050
BOOTSTRAP_DRAWS = 100_000
BOOTSTRAP_SEED = 20261205
ARMS = ("read_arrays", "positions_f64", "ase")
_INNER_CAP = 100_000


def type_group_counts(text: str) -> list[int] | None:
    """Per-type atom counts from a CON header, or None when it is not one.

    The count line is the eighth line: two header lines, the box, the
    angles, and two preamble lines, then the type count and this line.
    A zero-type frame has no count line.
    """
    lines = text.splitlines()
    if len(lines) < 7:
        return None
    head = lines[6].split()
    if len(head) != 1:
        return None
    try:
        n_types = int(head[0])
    except ValueError:
        return None
    if n_types == 0:
        return []
    if n_types < 0 or len(lines) < 8:
        return None
    parts = lines[7].split()
    if len(parts) != n_types:
        return None
    try:
        counts = [int(part) for part in parts]
    except ValueError:
        return None
    if any(count <= 0 for count in counts):
        return None
    return counts


def symbol_runs(symbols: list[str], counts: list[int] | None) -> list[tuple[str, int]]:
    """Runs in the same shape the cooked column stores."""
    grouped = _runs_matching_type_groups(symbols, counts)
    if grouped is not None:
        return grouped
    return _runs_from_atoms(symbols)


def symbol_runs_for_text(symbols: list[str], text: str) -> list[tuple[str, int]]:
    """Runs for one stored frame, using the type groups in its CON text."""
    return symbol_runs(symbols, type_group_counts(text))


def _runs_matching_type_groups(
    symbols: list[str], counts: list[int] | None
) -> list[tuple[str, int]] | None:
    if not counts or any(count <= 0 for count in counts):
        return None
    if sum(counts) != len(symbols):
        return None
    runs: list[tuple[str, int]] = []
    offset = 0
    for count in counts:
        group = symbols[offset : offset + count]
        if not group:
            return None
        symbol = group[0]
        if any(atom != symbol for atom in group):
            return None
        runs.append((symbol, count))
        offset += count
    return runs


# Canonical ``ElementKind::as_str`` for ``ElementKind::all_hosted``.
# The pair is ``dlpack_code`` and ``dlpack_bits``: 0 signed int, 1 unsigned,
# 2 float, 5 complex (real+imag), 6 bool. ``get_f64`` reads that storage
# after ``set_f64`` wrote the header mass into it.
_STORAGE_KINDS: dict[str, tuple[int, int]] = {
    "float64": (2, 64),
    "float32": (2, 32),
    "float16": (2, 16),
    "int8": (0, 8),
    "int16": (0, 16),
    "int32": (0, 32),
    "int64": (0, 64),
    "uint8": (1, 8),
    "uint16": (1, 16),
    "uint32": (1, 32),
    "uint64": (1, 64),
    "bool": (6, 8),
    "complex64": (5, 64),
    "complex128": (5, 128),
}

# ``ElementKind::parse`` spellings that are not the canonical name.
_STORAGE_ALIASES = {
    "f64": "float64",
    "double": "float64",
    "f32": "float32",
    "single": "float32",
    "f16": "float16",
    "half": "float16",
    "i8": "int8",
    "i16": "int16",
    "i32": "int32",
    "i64": "int64",
    "u8": "uint8",
    "u16": "uint16",
    "u32": "uint32",
    "u64": "uint64",
    "boolean": "bool",
    "c64": "complex64",
    "c128": "complex128",
}


def mass_storage_kinds() -> tuple[str, ...]:
    """Canonical mass storage kinds, in hosted-kind order."""
    return tuple(_STORAGE_KINDS)


def frame_masses(frame) -> np.ndarray:
    """Per-atom float64 masses. A zero-atom frame is length 0, not a NaN.

    ``mass_column`` is a float64 view. Any other stored kind leaves it unset
    until the atoms exist, and those atoms carry the header binary64 mass,
    not ``get_f64``. The value here is that header mass passed through the
    same ``set_f64`` / ``get_f64`` conversion the cooked column stores.
    """
    n_atoms = len(frame)
    if n_atoms == 0:
        return np.zeros((0,), dtype=np.float64)
    kind = _mass_kind(frame)
    if kind is None or _STORAGE_KINDS[kind] == (2, 64):
        column = frame.mass_column
        if column is not None:
            values = np.array(np.asarray(column, dtype=np.float64), copy=True)
            return values.reshape((n_atoms,))
        kind = "float64"
    spec = _STORAGE_KINDS[kind]
    values = np.empty((n_atoms,), dtype=np.float64)
    for index, atom in enumerate(frame.atoms):
        mass = atom.mass
        raw = 0.0 if mass is None else float(mass)
        values[index] = _project_stored(raw, spec)
    return values


def _mass_kind(frame) -> str | None:
    meta = frame.metadata
    if not isinstance(meta, dict):
        return None
    dtypes = meta.get("storage_dtypes")
    if not isinstance(dtypes, dict):
        return None
    kind = dtypes.get("masses")
    if not isinstance(kind, str):
        return None
    kind = _STORAGE_ALIASES.get(kind.strip().lower(), kind.strip().lower())
    if kind in _STORAGE_KINDS:
        return kind
    return None


def _project_stored(value: float, spec: tuple[int, int]) -> float:
    """``set_f64`` then ``get_f64`` for one DLPack ``(code, bits)`` pair."""
    code, bits = spec
    if code == 5:
        return _project_float(value, bits // 2)
    if code == 2:
        return _project_float(value, bits)
    if code == 6:
        # ``(v != 0.0) as u8 as f64``. NaN is not zero.
        return 0.0 if value == 0.0 else 1.0
    return _project_int(value, bits, signed=(code == 0))


def _project_float(value: float, bits: int) -> float:
    if bits == 64:
        return float(value)
    if bits == 32:
        return float(np.float32(value))
    if bits == 16:
        return _f16_to_f64(_f64_to_f16(value))
    return float(value)


def _project_int(value: float, bits: int, signed: bool) -> float:
    """Rust ``as`` from f64: trunc toward zero, saturate, NaN becomes 0."""
    if math.isnan(value):
        return 0.0
    if signed:
        lo = -(1 << (bits - 1))
        hi = (1 << (bits - 1)) - 1
    else:
        lo = 0
        hi = (1 << bits) - 1
    if math.isinf(value):
        stored = hi if value > 0.0 else lo
    else:
        stored = math.trunc(value)
        if stored > hi:
            stored = hi
        elif stored < lo:
            stored = lo
    return float(stored)


def _f64_to_f16(value: float) -> int:
    """``half`` 1.8 ``f64_to_f16_fallback``.

    readcon-core 0.26 builds ``half`` without ``use-intrinsics``, so this is
    the conversion ``set_f64`` uses. The low 32 mantissa bits are dropped
    before the round, which is not a correctly rounded f64-to-f16.
    """
    val = struct.unpack("<Q", struct.pack("<d", float(value)))[0]
    x = (val >> 32) & 0xFFFFFFFF
    sign = x & 0x80000000
    exp = x & 0x7FF00000
    man = x & 0x000FFFFF
    if exp == 0x7FF00000:
        nan_bit = 0 if man == 0 and (val & 0xFFFFFFFF) == 0 else 0x0200
        return ((sign >> 16) | 0x7C00 | nan_bit | (man >> 10)) & 0xFFFF
    half_sign = sign >> 16
    half_exp = ((exp >> 20) - 1023) + 15
    if half_exp >= 0x1F:
        return (half_sign | 0x7C00) & 0xFFFF
    if half_exp <= 0:
        if 10 - half_exp > 21:
            return half_sign & 0xFFFF
        man2 = man | 0x00100000
        half_man = man2 >> (11 - half_exp)
        round_bit = 1 << (10 - half_exp)
        if (man2 & round_bit) != 0 and (man2 & (3 * round_bit - 1)) != 0:
            half_man += 1
        return (half_sign | half_man) & 0xFFFF
    half_man = man >> 10
    round_bit = 0x200
    packed = half_sign | (half_exp << 10) | half_man
    if (man & round_bit) != 0 and (man & (3 * round_bit - 1)) != 0:
        packed += 1
    return packed & 0xFFFF


def _f16_to_f64(bits: int) -> float:
    """``half`` 1.8 ``f16_to_f64_fallback``."""
    i = bits & 0xFFFF
    if i & 0x7FFF == 0:
        return struct.unpack("<d", struct.pack("<Q", i << 48))[0]
    half_sign = i & 0x8000
    half_exp = i & 0x7C00
    half_man = i & 0x03FF
    sign = half_sign << 48
    if half_exp == 0x7C00:
        if half_man == 0:
            raw = sign | 0x7FF0000000000000
        else:
            raw = sign | 0x7FF8000000000000 | (half_man << 42)
        return struct.unpack("<d", struct.pack("<Q", raw))[0]
    if half_exp == 0:
        shift = (16 - half_man.bit_length()) - 6
        exp = (1023 - 15 - shift) << 52
        man = (half_man << (43 + shift)) & 0xFFFFFFFFFFFFF
        return struct.unpack("<d", struct.pack("<Q", sign | exp | man))[0]
    unbiased = (half_exp >> 10) - 15
    exp = (unbiased + 1023) << 52
    man = half_man << 42
    return struct.unpack("<d", struct.pack("<Q", sign | exp | man))[0]


def _runs_from_atoms(symbols: list[str]) -> list[tuple[str, int]]:
    runs: list[tuple[str, int]] = []
    for symbol in symbols:
        if runs and runs[-1][0] == symbol:
            name, count = runs[-1]
            runs[-1] = (name, count + 1)
            continue
        runs.append((symbol, 1))
    return runs


def type7(values: list[float], p: float) -> float:
    """Hyndman-Fan type-7 quantile. NumPy ``method='linear'``."""
    arr = np.sort(np.asarray(values, dtype=np.float64))
    n = int(arr.size)
    if n == 0:
        raise ValueError("empty sample")
    if n == 1:
        return float(arr[0])
    h = (n - 1) * p
    lo = int(np.floor(h))
    hi = int(np.ceil(h))
    w = h - lo
    return float(arr[lo] * (1.0 - w) + arr[hi] * w)


def median_type7(values: list[float]) -> float:
    """Type-7 median, checked against ``numpy.percentile``."""
    mid = type7(values, 0.5)
    np_mid = float(
        np.percentile(np.asarray(values, dtype=np.float64), 50, method="linear")
    )
    if not np.isclose(mid, np_mid, rtol=1e-12, atol=1e-15):
        raise AssertionError((mid, np_mid))
    return mid


def bootstrap_type7_interval(
    values: list[float],
    *,
    draws: int = BOOTSTRAP_DRAWS,
    seed: int = BOOTSTRAP_SEED,
) -> tuple[float, float]:
    """0.5 and 99.5 percentiles of ``draws`` type-7 medians.

    A new ``numpy.random.default_rng(seed)`` draws each interval, so two
    arms with the same samples get the same resamples.
    """
    rng = np.random.default_rng(seed)
    arr = np.asarray(values, dtype=np.float64)
    n = int(arr.size)
    if n == 0:
        raise ValueError("empty sample")
    if n == 1:
        medians = np.full(draws, float(arr[0]))
    else:
        picks = rng.integers(0, n, size=(draws, n))
        ordered = np.sort(arr[picks], axis=1)
        h = (n - 1) * 0.5
        lo = int(np.floor(h))
        hi = int(np.ceil(h))
        w = h - lo
        medians = ordered[:, lo] * (1.0 - w) + ordered[:, hi] * w
    low, high = np.percentile(medians, [0.5, 99.5], method="linear")
    return float(low), float(high)


def lead_order(index: int) -> tuple[str, ...]:
    """Arms for one round. The lead rotates by one arm each round."""
    start = index % len(ARMS)
    return ARMS[start:] + ARMS[:start]


def float_token(value: float) -> str:
    """Shortest round-trip spelling, including a signed zero."""
    value = float(value)
    if value == 0.0 and math.copysign(1.0, value) < 0.0:
        return "-0.0"
    return repr(value)


def synthetic_arrays(frame_index: int, n_atoms: int):
    """Lattice used by the one-frame bulk corpus.

    ``x = i * 0.125`` with ``y`` and ``z`` constant across atoms in a frame.
    """
    pos = np.zeros((n_atoms, 3), dtype=np.float64)
    pos[:, 0] = np.arange(n_atoms, dtype=np.float64) * np.float64(0.125)
    pos[:, 1] = np.float64(0.5)
    pos[:, 2] = np.float64(1.0 + frame_index)
    pos[0, 1] = np.float64(np.pi)
    if frame_index == 0:
        pos[0, 0] = np.float64(-0.0)
    if n_atoms > 1:
        pos[1, 2] = np.nextafter(np.float64(1.0), np.float64(2.0))
    forces = np.array(pos * np.float64(0.5), dtype=np.float64)
    forces[0, 0] = np.float64(-0.0)
    masses = np.full(n_atoms, np.float64(63.546), dtype=np.float64)
    energy = np.float64(-42.5) + np.float64(frame_index)
    cell = np.diag(np.array([10.5, 12.25, 8.0], dtype=np.float64))
    return pos, forces, masses, energy, cell


def _record_from_arrays(pos, forces, masses, energy, cell, frame_index: int) -> dict:
    n_atoms = int(pos.shape[0])
    symbols = ["Cu"] * n_atoms
    return {
        "symbols": symbols,
        "symbol_runs": symbol_runs(symbols, [n_atoms] if n_atoms else []),
        "positions": pos,
        "cell": cell,
        "pbc": (True, True, False),
        "masses": masses,
        "forces": forces,
        "energy": energy,
        "frame_index": frame_index,
    }


def _write_frame(buf: bytearray, frame_index: int, pos, forces, energy: float) -> None:
    if frame_index:
        buf.extend(b"\n")
    n_atoms = int(pos.shape[0])
    header = (
        '{"con_spec_minor":1,"con_spec_version":3,"energy":'
        + float_token(energy)
        + ',"frame_index":'
        + str(frame_index)
        + ',"lattice_vectors":[[10.5,0.0,0.0],[0.0,12.25,0.0],[0.0,0.0,8.0]],'
        + '"pbc":[true,true,false],"sections":["forces"],'
        + '"units":{"energy":"eV","length":"angstrom","mass":"amu",'
        + '"time":"(amu*angstrom^2/eV)^0.5"}}\n'
        + "10.5 12.25 8.0\n90.0 90.0 90.0\n\n\n1\n"
        + str(n_atoms)
        + "\n63.546\nCu\nCoordinates of Component 1\n"
    )
    buf.extend(header.encode())
    for i in range(n_atoms):
        x, y, z = pos[i]
        buf.extend(
            f"{float_token(x)} {float_token(y)} {float_token(z)} 0 {i}\n".encode()
        )
    buf.extend(b"\nCu\nForces of Component 1\n")
    for i in range(n_atoms):
        x, y, z = forces[i]
        buf.extend(
            f"{float_token(x)} {float_token(y)} {float_token(z)} 0 {i}\n".encode()
        )


def build_text_records(n_frames: int, n_atoms: int) -> tuple[str, list[dict]]:
    """CON text for the bulk corpus, and the arrays a read must return."""
    buf = bytearray(b"\n")
    records = []
    seen: set[bytes] = set()
    for i in range(n_frames):
        pos, forces, masses, energy, cell = synthetic_arrays(i, n_atoms)
        blob = np.ascontiguousarray(pos, dtype=np.float64).tobytes()
        if blob in seen:
            raise RuntimeError(f"refusing byte-identical frames at index {i}")
        seen.add(blob)
        _write_frame(buf, i, pos, forces, float(energy))
        records.append(_record_from_arrays(pos, forces, masses, energy, cell, i))
    return buf.decode(), records


def build_atom_records(n_frames: int, n_atoms: int) -> list[Atoms]:
    """ASE rows for the same lattice the CON text stores."""
    atoms_out: list[Atoms] = []
    for i in range(n_frames):
        pos, forces, masses, energy, cell = synthetic_arrays(i, n_atoms)
        symbols = ["Cu"] * n_atoms
        atoms = Atoms(
            symbols,
            positions=pos.copy(),
            cell=cell.copy(),
            pbc=(True, True, False),
            masses=masses.copy(),
        )
        atoms.calc = SinglePointCalculator(
            atoms, energy=float(energy), forces=forces.copy()
        )
        atoms.info["frame_index"] = i
        atoms_out.append(atoms)
    return atoms_out


def open_readcon(path: Path):
    """Read-only open. A writable open commits, and a read must not fsync.

    This build's constructor is ``(path, readonly)``. It has no ``warm``
    argument. The warm row keeps this handle open across samples.
    """
    return ConCorpus(str(path), readonly=True)


def open_ase_reader(path: Path):
    """Read connection. No commit, so a timed read does not fsync."""
    db = connect(str(path))

    def _connect():
        con = sqlite3.connect(db.filename, timeout=20)
        con.execute("PRAGMA query_only=ON")
        return con

    db._connect = _connect  # type: ignore[method-assign]
    base = SQLite3Database.managed_connection

    @contextmanager
    def managed(self, commit_frequency: int = 2**31 - 1):
        with base(self, commit_frequency=commit_frequency) as con:
            yield con

    db.managed_connection = managed.__get__(db, type(db))  # type: ignore[method-assign]
    db.connection = db._connect()
    db.change_count = 0
    return db


def _fixed_mask(atoms) -> np.ndarray:
    """Per-axis fixed flags ASE stored on the row."""
    mask = np.zeros((len(atoms), 3), dtype=np.uint8)
    for constraint in atoms.constraints:
        indices = np.asarray(constraint.index, dtype=np.int64).reshape(-1)
        if indices.size == 0:
            continue
        if constraint.__class__.__name__ == "FixAtoms":
            mask[indices] = 1
            continue
        bits = getattr(constraint, "mask", None)
        if bits is None:
            continue
        flags = np.asarray(bits, dtype=bool).reshape(-1)
        if flags.size != 3:
            continue
        mask[np.ix_(indices, np.flatnonzero(flags))] = 1
    return mask


def materialize_ase(rows) -> dict:
    """Same columns ``read_arrays`` returns. Built inside the timed read."""
    positions = []
    velocities = []
    masses = []
    numbers = []
    constraints = []
    cells = []
    forces = []
    energy = []
    energy_set = []
    frame_index = []
    frame_index_set = []
    pbc = []
    runs = []
    for row in rows:
        atoms = row.toatoms()
        n = len(atoms)
        symbols = list(atoms.get_chemical_symbols())
        positions.append(np.array(atoms.positions, dtype=np.float64, copy=True))
        masses.append(
            np.array(atoms.get_masses(), dtype=np.float64, copy=True).reshape((n,))
        )
        numbers.append(np.array(atoms.get_atomic_numbers(), dtype=np.uint32, copy=True))
        constraints.append(_fixed_mask(atoms))
        vel = atoms.get_velocities()
        if vel is None:
            velocities.append(np.zeros((n, 3), dtype=np.float64))
        else:
            velocities.append(np.array(vel, dtype=np.float64, copy=True))
        cells.append(np.array(atoms.cell.array, dtype=np.float64, copy=True))
        if getattr(row, "forces", None) is None:
            forces.append(None)
        else:
            forces.append(np.array(row.forces, dtype=np.float64, copy=True))
        stored_energy = getattr(row, "energy", None)
        has_energy = stored_energy is not None
        energy.append(np.float64(stored_energy if has_energy else 0.0))
        energy_set.append(has_energy)
        if "frame_index" in row.key_value_pairs:
            frame_index.append(np.float64(int(row.key_value_pairs["frame_index"])))
            frame_index_set.append(True)
        else:
            frame_index.append(np.float64(0.0))
            frame_index_set.append(False)
        pbc.append(tuple(bool(flag) for flag in atoms.pbc))
        runs.append(symbol_runs(symbols, [n] if n else []))
    force_arr = None
    if forces and all(item is not None for item in forces):
        force_arr = np.stack(forces, axis=0)
    return {
        "n_frames": len(rows),
        "n_atoms": int(positions[0].shape[0]) if positions else 0,
        "positions": np.stack(positions, axis=0) if positions else np.zeros((0, 0, 3)),
        "velocities": np.stack(velocities, axis=0)
        if velocities
        else np.zeros((0, 0, 3)),
        "masses": np.stack(masses, axis=0) if masses else np.zeros((0, 0)),
        "numbers": np.stack(numbers, axis=0)
        if numbers
        else np.zeros((0, 0), dtype=np.uint32),
        "constraints": np.stack(constraints, axis=0)
        if constraints
        else np.zeros((0, 0, 3), dtype=np.uint8),
        "cell": np.stack(cells, axis=0) if cells else np.zeros((0, 3, 3)),
        "forces": force_arr,
        "energy": np.asarray(energy, dtype=np.float64),
        "energy_set": energy_set,
        "frame_index": np.asarray(frame_index, dtype=np.float64),
        "frame_index_set": frame_index_set,
        "pbc": pbc,
        "symbol_runs": runs,
        "bulk_path": None,
    }


def _selected_indexes(db, traj_id, frame_idx=None, index_min=None, index_max=None):
    """Frame indexes for one read. ``select`` does not decode a cooked blob."""
    if frame_idx is not None and (index_min is not None or index_max is not None):
        raise AssertionError("frame_idx and index_min/index_max are different reads")
    if frame_idx is not None:
        return [int(frame_idx)]
    indexes = sorted(int(key[1]) for key in db.select(traj_id=int(traj_id)))
    if index_min is None and index_max is None:
        return indexes
    lo = 0 if index_min is None else int(index_min)
    hi = None if index_max is None else int(index_max)
    return [i for i in indexes if i >= lo and (hi is None or i <= hi)]


def _cooked_bulk(db, traj_id, indexes) -> bool:
    """True when every selected frame has a valid cooked blob.

    ``has_valid_cooked_soa`` decodes the blob. Call this outside the clock.
    """
    return bool(indexes) and all(
        db.has_valid_cooked_soa(int(traj_id), int(index)) for index in indexes
    )


def materialize_xyz(
    db, traj_id, frame_idx=None, index_min=None, index_max=None, *, cooked=None
):
    """Columns of one trajectory.

    ``read_arrays`` is used when every selected frame has a cooked blob.
    That call copies the RCSO columns and does not parse CON when the blob
    carries the extended blocks. Otherwise positions are ``positions_f64``
    and the other columns come from the stored frame text.
    ``bulk_path`` is ``read_arrays`` or ``positions_f64``.
    ``READCON_BULK_PATH`` forces one of those while the cooked blobs stay.
    ``cooked`` skips a second blob decode when the caller already checked.
    """
    indexes = _selected_indexes(db, traj_id, frame_idx, index_min, index_max)
    forced = os.environ.get("READCON_BULK_PATH", "")
    if forced == "positions_f64":
        use_cooked = False
    else:
        if cooked is None:
            cooked = _cooked_bulk(db, traj_id, indexes)
        if forced == "read_arrays" and not cooked:
            raise AssertionError("read_arrays requested without cooked bulk arrays")
        use_cooked = bool(cooked)
    if use_cooked:
        kwargs = {}
        if frame_idx is not None:
            kwargs["frame_idx"] = int(frame_idx)
        else:
            if index_min is not None:
                kwargs["index_min"] = int(index_min)
            if index_max is not None:
                kwargs["index_max"] = int(index_max)
        got = db.read_arrays(int(traj_id), **kwargs)
        got["bulk_path"] = "read_arrays"
        return got
    positions = []
    forces = []
    velocities = []
    masses = []
    numbers = []
    constraints = []
    cells = []
    energy = []
    energy_set = []
    frame_index = []
    frame_index_set = []
    pbc = []
    runs = []
    any_forces = False
    for index in indexes:
        pos = np.asarray(db.positions_f64(int(traj_id), int(index)), dtype=np.float64)
        text = db.get_frame_text(int(traj_id), int(index))
        parsed = readcon.read_con_string(text)[0]
        parsed_pos = np.asarray(parsed.xyz, dtype=np.float64)
        if pos.shape != parsed_pos.shape or pos.tobytes() != parsed_pos.tobytes():
            raise AssertionError("positions_f64 differs from the stored frame")
        positions.append(pos)
        force = parsed.forces_array()
        if force is None:
            forces.append(None)
        else:
            any_forces = True
            forces.append(np.asarray(force, dtype=np.float64))
        vel = parsed.velocities_array()
        n_atoms = int(pos.shape[0])
        if vel is None:
            velocities.append(np.zeros((n_atoms, 3), dtype=np.float64))
        else:
            velocities.append(np.asarray(vel, dtype=np.float64))
        masses.append(frame_masses(parsed))
        numbers.append(np.asarray(parsed.atomic_numbers(), dtype=np.uint32))
        constraints.append(np.asarray(parsed.fixed_mask_array(), dtype=np.uint8))
        cells.append(np.asarray(parsed.cell_matrix, dtype=np.float64))
        value = parsed.energy
        has_energy = value is not None
        energy.append(np.float64(value if has_energy else 0.0))
        energy_set.append(has_energy)
        raw_index = parsed.frame_index
        has_index = raw_index is not None
        frame_index.append(np.float64(raw_index if has_index else 0.0))
        frame_index_set.append(bool(has_index))
        pbc.append(tuple(bool(flag) for flag in parsed.pbc_effective))
        symbols = list(parsed.symbols)
        runs.append(symbol_runs(symbols, [n_atoms] if n_atoms else []))
    if any_forces and any(item is None for item in forces):
        raise AssertionError("forces")
    return {
        "n_frames": len(indexes),
        "n_atoms": int(positions[0].shape[0]) if positions else 0,
        "positions": np.stack(positions) if positions else np.zeros((0, 0, 3)),
        "forces": np.stack(forces) if any_forces else None,
        "velocities": np.stack(velocities) if velocities else np.zeros((0, 0, 3)),
        "masses": np.stack(masses) if masses else np.zeros((0, 0)),
        "numbers": np.stack(numbers) if numbers else np.zeros((0, 0), dtype=np.uint32),
        "constraints": np.stack(constraints)
        if constraints
        else np.zeros((0, 0, 3), dtype=np.uint8),
        "cell": np.stack(cells) if cells else np.zeros((0, 3, 3)),
        "energy": np.asarray(energy, dtype=np.float64),
        "energy_set": energy_set,
        "frame_index": np.asarray(frame_index, dtype=np.float64),
        "frame_index_set": frame_index_set,
        "pbc": pbc,
        "symbol_runs": runs,
        "bulk_path": "positions_f64",
    }


def _frame_at(values, index: int, n_frames: int):
    """One frame as a view. A single stored frame may already be unbatched."""
    arr = np.asarray(values)
    if n_frames == 1 and arr.shape[:1] != (1,):
        return arr
    return arr[index]


def check_materialized(got: dict, records: list[dict]) -> None:
    """Both tools return this shape. A mismatch aborts the run."""
    from ase.data import atomic_numbers

    n_frames = len(records)
    pos = got["positions"]
    masses = got["masses"]
    numbers = got["numbers"]
    constraints = got["constraints"]
    velocities = got["velocities"]
    cell = got["cell"]
    forces = got.get("forces")
    for i, rec in enumerate(records):
        if (
            _frame_at(pos, i, n_frames).tobytes()
            != np.asarray(rec["positions"]).tobytes()
        ):
            raise AssertionError("positions")
        if (
            _frame_at(masses, i, n_frames).tobytes()
            != np.asarray(rec["masses"]).tobytes()
        ):
            raise AssertionError("masses")
        got_z = _frame_at(numbers, i, n_frames).astype(np.uint32, copy=False)
        exp_z = np.array(
            [atomic_numbers[sym] for sym in rec["symbols"]], dtype=np.uint32
        )
        if got_z.tobytes() != exp_z.tobytes():
            raise AssertionError("numbers")
        got_c = _frame_at(constraints, i, n_frames)
        if rec.get("constraints") is None:
            if np.any(got_c):
                raise AssertionError("constraints")
        elif (
            got_c.tobytes() != np.asarray(rec["constraints"], dtype=np.uint8).tobytes()
        ):
            raise AssertionError("constraints")
        got_v = _frame_at(velocities, i, n_frames)
        if rec.get("velocities") is None:
            if np.any(got_v):
                raise AssertionError("velocities")
        elif got_v.tobytes() != np.asarray(rec["velocities"]).tobytes():
            raise AssertionError("velocities")
        if _frame_at(cell, i, n_frames).tobytes() != np.asarray(rec["cell"]).tobytes():
            raise AssertionError("cell")
        if rec.get("forces") is not None:
            if forces is None:
                raise AssertionError("forces missing")
            if (
                _frame_at(forces, i, n_frames).tobytes()
                != np.asarray(rec["forces"]).tobytes()
            ):
                raise AssertionError("forces")
    energy = np.asarray(got["energy"], dtype=np.float64)
    if (
        len(energy) != n_frames
        or len(got["energy_set"]) != n_frames
        or len(got["frame_index_set"]) != n_frames
        or len(got["frame_index"]) != n_frames
        or len(got["pbc"]) != n_frames
        or len(got["symbol_runs"]) != n_frames
    ):
        raise AssertionError("frame count")
    for i, rec in enumerate(records):
        if rec.get("energy") is not None:
            if not got["energy_set"][i]:
                raise AssertionError("energy missing")
            if np.float64(energy[i]).tobytes() != np.float64(rec["energy"]).tobytes():
                raise AssertionError(("energy", float(energy[i]), rec["energy"]))
        elif got["energy_set"][i]:
            raise AssertionError("energy unexpected")
        if rec.get("frame_index") is None:
            if got["frame_index_set"][i]:
                raise AssertionError("frame_index_set")
        else:
            if not got["frame_index_set"][i]:
                raise AssertionError("frame_index_set")
            got_index = got["frame_index"][i]
            if (
                isinstance(got_index, (bool, np.bool_))
                or got_index != rec["frame_index"]
            ):
                raise AssertionError("frame_index")
        if tuple(bool(x) for x in got["pbc"][i]) != tuple(bool(x) for x in rec["pbc"]):
            raise AssertionError("pbc")
        expect_runs = rec.get("symbol_runs") or symbol_runs(rec["symbols"], None)
        if [tuple(run) for run in got["symbol_runs"][i]] != list(expect_runs):
            raise AssertionError("symbols")


def sample_operation(run, teardown=None, span: float = SAMPLE_S) -> dict:
    """Time ``run`` only. ``teardown`` stays outside the clock.

    A call that already covers ``span`` is the sample. A shorter call is
    repeated until the timed spans add up to it, and the sample is their mean.
    """
    total = 0.0
    count = 0
    collect = gc.isenabled()
    try:
        while True:
            try:
                if collect:
                    gc.disable()
                t0 = time.perf_counter()
                run()
                dt = time.perf_counter() - t0
            finally:
                if collect:
                    gc.enable()
                if teardown is not None:
                    teardown()
            total += dt
            count += 1
            if count >= _INNER_CAP or total >= span:
                break
    finally:
        if collect:
            gc.enable()
    return {
        "seconds": total / count if count else 0.0,
        "inner_n": count,
        "timed_span_s": total,
    }


def _insert_readcon(corpus: Path, text: str, n_frames: int) -> int:
    db = ConCorpus(str(corpus))
    n = db.append_trajectory_str(1, text, source="traj.con")
    if int(n) != n_frames:
        raise AssertionError(n)
    cooked = int(db.recook_all())
    del db
    gc.collect()
    return cooked


def _insert_ase(path: Path, atoms_list: list[Atoms]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    con = sqlite3.connect(path)
    try:
        con.execute("PRAGMA journal_mode=DELETE")
        con.execute("PRAGMA synchronous=FULL")
        con.commit()
    finally:
        con.close()
    db = connect(str(path))
    try:
        for atoms in atoms_list:
            db.write(atoms, frame_index=int(atoms.info["frame_index"]))
    finally:
        if db.connection is not None:
            db.connection.close()
            db.connection = None


def _arm_tool(arm: str) -> str:
    if arm == "ase":
        return "ASE"
    return "readcon-db"


def warm_bulk_read(
    *,
    n_atoms: int,
    n_frames: int = 1,
    n_samples: int = N_SAMPLES,
    span_s: float = SAMPLE_S,
    out: Path | None = None,
) -> dict:
    """Insert one corpus, recook it, and time the warm interleaved full read."""
    if n_atoms < 1 or n_frames < 1 or n_samples < 1:
        raise ValueError("n_atoms, n_frames, and n_samples must be positive")
    name = f"atoms-{n_atoms}" if n_frames == 1 else f"frames-{n_frames}"
    text, records = build_text_records(n_frames, n_atoms)
    atoms_list = build_atom_records(n_frames, n_atoms)
    samples: dict[str, list[float]] = {arm: [] for arm in ARMS}
    inner: dict[str, list[int]] = {arm: [] for arm in ARMS}
    print(
        f"workload {name} frames={n_frames} atoms={n_atoms} "
        f"n={n_samples} warmup={WARMUP} span_s={span_s}",
        flush=True,
    )
    with tempfile.TemporaryDirectory(prefix="fair-bulk-") as tmp:
        root = Path(tmp)
        corpus = root / "corpus"
        cooked = _insert_readcon(corpus, text, n_frames)
        print(f"recooked {cooked} frames", flush=True)
        _insert_ase(root / "atoms.db", atoms_list)
        reader = open_readcon(corpus)
        ase_db = open_ase_reader(root / "atoms.db")
        paused = gc.isenabled()
        if paused:
            gc.disable()
        try:
            _run_rounds(
                reader,
                ase_db,
                records,
                name,
                n_samples,
                span_s,
                samples,
                inner,
            )
        finally:
            if paused:
                gc.enable()
            del reader
            if ase_db.connection is not None:
                ase_db.connection.close()
                ase_db.connection = None
            gc.collect()
    rows = []
    for arm in ARMS:
        low, high = bootstrap_type7_interval(samples[arm])
        rows.append(
            {
                "tool": _arm_tool(arm),
                "bulk_path": None if arm == "ase" else arm,
                "median_s": median_type7(samples[arm]),
                "min_s": float(min(samples[arm])),
                "max_s": float(max(samples[arm])),
                "n": len(samples[arm]),
                "warmup": WARMUP,
                "rayon_num_threads": os.environ.get("RAYON_NUM_THREADS", "unset"),
                "samples_s": [float(v) for v in samples[arm]],
                "inner_n": inner[arm],
                "fidelity": "exact",
                "ci99_low_s": low,
                "ci99_high_s": high,
            }
        )
    by_path = {row["bulk_path"]: row for row in rows}
    ase_med = by_path[None]["median_s"]
    result = {
        "workload": name,
        "n_frames": n_frames,
        "n_atoms": n_atoms,
        "op": "full_read",
        "cache": "warm",
        "n": n_samples,
        "warmup": WARMUP,
        "span_s": span_s,
        "order": "interleaved serial, rotating lead",
        "bootstrap": {
            "resamples": BOOTSTRAP_DRAWS,
            "seed": BOOTSTRAP_SEED,
            "statistic": "type7 median",
            "interval": "percentile",
            "method": "linear",
            "percentiles": [0.5, 99.5],
        },
        "rows": rows,
    }
    if ase_med:
        result["ratio_read_arrays_over_ase"] = (
            by_path["read_arrays"]["median_s"] / ase_med
        )
        result["ratio_positions_f64_over_ase"] = (
            by_path["positions_f64"]["median_s"] / ase_med
        )
    for row in rows:
        label = row["bulk_path"] or "ase"
        print(
            f"summary arm={label} tool={row['tool']} median_s={row['median_s']} "
            f"min_s={row['min_s']} max_s={row['max_s']} "
            f"ci99_low_s={row['ci99_low_s']} ci99_high_s={row['ci99_high_s']} "
            f"n={row['n']} fidelity={row['fidelity']}",
            flush=True,
        )
    if out is not None:
        out.mkdir(parents=True, exist_ok=True)
        (out / f"{name}-warm.json").write_text(json.dumps(result, indent=2) + "\n")
    return result


def _run_rounds(
    reader, ase_db, records, name, n_samples, span_s, samples, inner
) -> None:
    holder: dict = {}
    saved_path = os.environ.get("READCON_BULK_PATH")
    indexes = _selected_indexes(reader, 1)
    if not _cooked_bulk(reader, 1, indexes):
        raise AssertionError("read_arrays requested without cooked bulk arrays")

    def fetch(arm: str):
        if arm == "ase":
            rows = list(ase_db.select())
            rows.sort(key=lambda row: int(row.key_value_pairs["frame_index"]))
            return materialize_ase(rows)
        # ``cooked=True`` is the check above. Neither arm decodes the blob again.
        return materialize_xyz(reader, 1, cooked=True)

    def select_arm(arm: str) -> None:
        if arm == "ase":
            os.environ.pop("READCON_BULK_PATH", None)
        else:
            os.environ["READCON_BULK_PATH"] = arm

    def check(arm: str) -> None:
        got = holder.pop("got", None)
        if got is None:
            return
        check_materialized(got, records)
        path = got.get("bulk_path")
        if arm == "ase":
            if path is not None:
                raise AssertionError(path)
        elif path != arm:
            raise AssertionError((arm, path))

    def once(arm: str) -> None:
        holder["got"] = fetch(arm)
        check(arm)

    try:
        for arm in ARMS:
            select_arm(arm)
            once(arm)
            print(
                f"warmup protocol=fair workload={name} op=full_read "
                f"arm={arm} cache=warm",
                flush=True,
            )
        for index in range(n_samples):
            order = lead_order(index)
            for arm in order:
                select_arm(arm)

                def run(arm=arm) -> None:
                    holder["got"] = fetch(arm)

                def teardown(arm=arm) -> None:
                    check(arm)

                stat = sample_operation(run, teardown, span=span_s)
                samples[arm].append(stat["seconds"])
                inner[arm].append(stat["inner_n"])
                print(
                    f"sample protocol=fair workload={name} op=full_read arm={arm} "
                    f"cache=warm i={index} lead={order[0]} seconds={stat['seconds']} "
                    f"inner_n={stat['inner_n']} timed_span_s={stat['timed_span_s']:.6f} "
                    f"fidelity=exact",
                    flush=True,
                )
        if not _cooked_bulk(reader, 1, indexes):
            raise AssertionError("read_arrays requested without cooked bulk arrays")
    finally:
        if saved_path is None:
            os.environ.pop("READCON_BULK_PATH", None)
        else:
            os.environ["READCON_BULK_PATH"] = saved_path


def main(argv: list[str] | None = None) -> None:
    ap = argparse.ArgumentParser(description="Warm readcon-db versus ASE bulk read")
    ap.add_argument("--atoms", type=int, default=None)
    ap.add_argument("--frames", type=int, default=1)
    ap.add_argument("--n", type=int, default=None)
    ap.add_argument("--span", type=float, default=None)
    ap.add_argument("--smoke", action="store_true")
    ap.add_argument("--out", type=Path, default=None)
    args = ap.parse_args(argv)
    if args.smoke:
        n_atoms = 8 if args.atoms is None else args.atoms
        n_samples = 2 if args.n is None else args.n
    else:
        n_atoms = 100_000 if args.atoms is None else args.atoms
        if args.n is None:
            n_samples = int(os.environ.get("READCON_DB_N_SAMPLES", str(N_SAMPLES)))
        else:
            n_samples = args.n
    if args.span is not None:
        span = args.span
    elif os.environ.get("READCON_DB_READ_SPAN_S"):
        span = float(os.environ["READCON_DB_READ_SPAN_S"])
    else:
        span = SAMPLE_S
    warm_bulk_read(
        n_atoms=n_atoms,
        n_frames=args.frames,
        n_samples=n_samples,
        span_s=span,
        out=args.out,
    )


if __name__ == "__main__":
    main()
