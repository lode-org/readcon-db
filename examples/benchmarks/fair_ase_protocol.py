"""Column helpers for the fair ASE protocol.

Symbol runs follow the cooked column. One run per type group when every
atom in the group has that symbol, so two adjacent groups of the same
symbol stay two runs. Consecutive symbols merge only when the type
groups do not describe the atoms.
"""

from __future__ import annotations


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


def _runs_from_atoms(symbols: list[str]) -> list[tuple[str, int]]:
    runs: list[tuple[str, int]] = []
    for symbol in symbols:
        if runs and runs[-1][0] == symbol:
            name, count = runs[-1]
            runs[-1] = (name, count + 1)
            continue
        runs.append((symbol, 1))
    return runs
