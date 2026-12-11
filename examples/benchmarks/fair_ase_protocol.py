"""Column helpers for the fair ASE protocol.

Symbol runs follow the cooked column. One run per type group when every
atom in the group has that symbol, so two adjacent groups of the same
symbol stay two runs. Consecutive symbols merge only when the type
groups do not describe the atoms.
"""

from __future__ import annotations

import math
import struct

import numpy as np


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
