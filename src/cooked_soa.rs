//! Optional **cooked SoA** payload: derived binary numerics beside authoritative CON text.
//!
//! RCSO is **non-authoritative**. CON text in `frames` is the sole authority.
//!
//! # Why CON text is still required (RCSO is **not** fully equivalent)
//!
//! A current cook stores positions, optional forces and velocities, then masses,
//! a constraint mask, the 3×3 cell, and symbol runs. [`CookedSoa::decode`] still
//! stops after the numeric columns, so an older reader keeps working. JSON
//! metadata, section labels, and the exact CON bytes stay in `frames`. RCSO
//! cannot replace that text for xxHash3 dedup, join/split, `reindex`, or export.
//! The gain is skipping the CON parse when the blob already holds the columns
//! a fair read needs.
//!
//! Layout (little-endian, version 1):
//! - magic `RCSO` (4 bytes)
//! - version `u32` (=1)
//! - natoms `u32`
//! - flags `u32` (bit0 forces, bit1 velocities, bits 2–6 the extended blocks)
//! - pos_dtype `u8` (0 = f64 row-major N×3); pad 3 bytes
//! - reserved `u32` (=0)
//! - positions: `natoms * 3` f64 LE
//! - forces (if bit0): `natoms * 3` f64 LE
//! - velocities (if bit1): `natoms * 3` f64 LE
//! - when bits 2–6 are all set: mass mode, constraint mode, 3×3 cell, energy,
//!   frame index (`u64`), pbc, and `(symbol, count)` runs
//!
//! A blob without bits 2–6 is the older numeric payload. Callers parse CON for
//! the missing columns. Never used for xxHash dedup or secondary index rebuild.
//! Rebuild by re-parsing CON text → [`CookedSoa::encode_frame`].

use readcon_core::types::ConFrame;

use crate::error::{Error, Result};

pub const COOKED_MAGIC: &[u8; 4] = b"RCSO";
pub const COOKED_VERSION: u32 = 1;
pub const DTYPE_F64: u8 = 0;

pub const FLAG_FORCES: u32 = 1 << 0;
pub const FLAG_VELOCITIES: u32 = 1 << 1;
/// Per-atom masses follow the numeric columns.
pub const FLAG_MASSES: u32 = 1 << 2;
/// Atomic numbers are derived from the symbol runs, not stored as their own block.
pub const FLAG_NUMBERS: u32 = 1 << 3;
/// Constraint mask follows the masses.
pub const FLAG_CONSTRAINTS: u32 = 1 << 4;
/// Row-major 3×3 cell follows the constraint mask.
pub const FLAG_CELL: u32 = 1 << 5;
/// Energy, frame index, pbc, and symbol runs.
pub const FLAG_META: u32 = 1 << 6;

const EXTENDED_FLAGS: u32 = FLAG_MASSES | FLAG_NUMBERS | FLAG_CONSTRAINTS | FLAG_CELL | FLAG_META;

const HEADER_LEN: usize = 4 + 4 + 4 + 4 + 1 + 3 + 4; // 24

/// Decoded cooked numerics (always f64 for v1).
#[derive(Clone, Debug, PartialEq)]
pub struct CookedSoa {
    /// Atom count. Positions, forces, and velocities use this length.
    pub natoms: u32,
    /// Cartesian coordinates, one row per atom.
    pub positions: Vec<[f64; 3]>,
    /// Forces, present only when the cooked blob stored them.
    pub forces: Option<Vec<[f64; 3]>>,
    /// Velocities, present only when the cooked blob stored them.
    pub velocities: Option<Vec<[f64; 3]>>,
}

impl CookedSoa {
    /// Encode one frame as an RCSO blob. CON text stays the authority.
    pub fn encode_frame(frame: &ConFrame) -> Result<Vec<u8>> {
        let n = frame.atom_data.len();
        if n > u32::MAX as usize {
            return Err(Error::Message("too many atoms for cooked SoA".into()));
        }
        let natoms = n as u32;
        let mut flags = 0u32;
        let has_f = frame.atom_data.iter().any(|a| a.force().is_some());
        let has_v = frame.atom_data.iter().any(|a| a.velocity().is_some());
        if has_f {
            flags |= FLAG_FORCES;
        }
        if has_v {
            flags |= FLAG_VELOCITIES;
        }

        let mut out =
            Vec::with_capacity(HEADER_LEN + n * 3 * 8 * (1 + has_f as usize + has_v as usize));
        out.extend_from_slice(COOKED_MAGIC);
        out.extend_from_slice(&COOKED_VERSION.to_le_bytes());
        out.extend_from_slice(&natoms.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.push(DTYPE_F64);
        out.extend_from_slice(&[0u8; 3]);
        out.extend_from_slice(&0u32.to_le_bytes());

        for i in 0..n {
            for c in frame.xyz_at(i) {
                out.extend_from_slice(&c.to_le_bytes());
            }
        }
        if has_f {
            for a in &frame.atom_data {
                let f = a.force().unwrap_or([0.0; 3]);
                for c in f {
                    out.extend_from_slice(&c.to_le_bytes());
                }
            }
        }
        if has_v {
            for a in &frame.atom_data {
                let v = a.velocity().unwrap_or([0.0; 3]);
                for c in v {
                    out.extend_from_slice(&c.to_le_bytes());
                }
            }
        }
        append_extended(&mut out, frame)?;
        flags |= EXTENDED_FLAGS;
        out[12..16].copy_from_slice(&flags.to_le_bytes());
        Ok(out)
    }

    /// Decode an RCSO blob. A bad magic, version, or length is an error.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < HEADER_LEN {
            return Err(Error::Message("cooked SoA truncated header".into()));
        }
        if &bytes[0..4] != COOKED_MAGIC {
            return Err(Error::Message("cooked SoA bad magic".into()));
        }
        let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        if version != COOKED_VERSION {
            return Err(Error::Message(format!(
                "cooked SoA unsupported version {version}"
            )));
        }
        let natoms = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let flags = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let dtype = bytes[16];
        if dtype != DTYPE_F64 {
            return Err(Error::Message(format!(
                "cooked SoA unsupported dtype {dtype}"
            )));
        }
        let n = natoms as usize;
        let block = n
            .checked_mul(3)
            .ok_or_else(|| Error::Message("overflow".into()))?;
        let block_bytes = block
            .checked_mul(8)
            .ok_or_else(|| Error::Message("overflow".into()))?;
        let mut need = HEADER_LEN + block_bytes;
        let has_f = flags & FLAG_FORCES != 0;
        let has_v = flags & FLAG_VELOCITIES != 0;
        if has_f {
            need = need
                .checked_add(block_bytes)
                .ok_or_else(|| Error::Message("overflow".into()))?;
        }
        if has_v {
            need = need
                .checked_add(block_bytes)
                .ok_or_else(|| Error::Message("overflow".into()))?;
        }
        if bytes.len() < need {
            return Err(Error::Message("cooked SoA truncated body".into()));
        }

        let mut off = HEADER_LEN;
        let positions = read_vec3_block(&bytes[off..off + block_bytes], n)?;
        off += block_bytes;
        let forces = if has_f {
            let f = read_vec3_block(&bytes[off..off + block_bytes], n)?;
            off += block_bytes;
            Some(f)
        } else {
            None
        };
        let velocities = if has_v {
            let v = read_vec3_block(&bytes[off..off + block_bytes], n)?;
            Some(v)
        } else {
            None
        };
        let _ = off;
        Ok(Self {
            natoms,
            positions,
            forces,
            velocities,
        })
    }

    /// Prefer cooked bytes; return None if missing/invalid (caller parses CON).
    pub fn try_decode(bytes: &[u8]) -> Option<Self> {
        Self::decode(bytes).ok()
    }
}

/// Header plus the position, force, and velocity columns.
///
/// Extended flag bits are cleared and the trailing blocks are dropped, which
/// is the blob `cook_frame` wrote before those blocks existed.
#[cfg(test)]
pub(crate) fn numeric_only_blob(bytes: &[u8]) -> Result<Vec<u8>> {
    let decoded = CookedSoa::decode(bytes)?;
    let flags = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    let mut blocks = 1usize;
    if decoded.forces.is_some() {
        blocks += 1;
    }
    if decoded.velocities.is_some() {
        blocks += 1;
    }
    let n = decoded.natoms as usize;
    let end = HEADER_LEN
        .checked_add(
            n.checked_mul(3)
                .and_then(|cols| cols.checked_mul(8))
                .and_then(|one| one.checked_mul(blocks))
                .ok_or_else(|| Error::Message("overflow".into()))?,
        )
        .ok_or_else(|| Error::Message("overflow".into()))?;
    if bytes.len() < end {
        return Err(Error::Message("cooked SoA truncated body".into()));
    }
    let mut out = bytes[..end].to_vec();
    let numeric = flags & (FLAG_FORCES | FLAG_VELOCITIES);
    out[12..16].copy_from_slice(&numeric.to_le_bytes());
    Ok(out)
}

/// One frame of the columns a fair read materializes.
///
/// Positions and velocities are row-major `f64`. Velocities are zeros when
/// the frame stored none. `constraints` is `n_atoms * 3` bytes, 1 on a fixed axis.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MaterializedFrame {
    pub(crate) n_atoms: u32,
    pub(crate) positions: Vec<f64>,
    pub(crate) forces: Vec<f64>,
    pub(crate) velocities: Vec<f64>,
    pub(crate) velocities_set: bool,
    pub(crate) masses: Vec<f64>,
    pub(crate) numbers: Vec<u32>,
    pub(crate) constraints: Vec<u8>,
    pub(crate) cell: [f64; 9],
    pub(crate) energy: f64,
    pub(crate) energy_set: bool,
    /// Stored frame index. Zero when `frame_index_set` is false.
    /// An integer, so values past 2^53 stay exact.
    pub(crate) frame_index: u64,
    pub(crate) frame_index_set: bool,
    pub(crate) pbc: [bool; 3],
    pub(crate) pbc_set: bool,
    pub(crate) symbol_runs: Vec<(String, u32)>,
}

impl MaterializedFrame {
    /// Copy a current RCSO blob. `None` when the extended blocks are absent.
    pub(crate) fn from_blob(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < HEADER_LEN || &bytes[0..4] != COOKED_MAGIC {
            return None;
        }
        let version = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
        if version != COOKED_VERSION || bytes.get(16)? != &DTYPE_F64 {
            return None;
        }
        let natoms = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?);
        let flags = u32::from_le_bytes(bytes.get(12..16)?.try_into().ok()?);
        if flags & EXTENDED_FLAGS != EXTENDED_FLAGS {
            return None;
        }
        let n = natoms as usize;
        let mut off = HEADER_LEN;
        let positions = take_f64(bytes, &mut off, n.checked_mul(3)?)?;
        let forces = if flags & FLAG_FORCES != 0 {
            take_f64(bytes, &mut off, n.checked_mul(3)?)?
        } else {
            Vec::new()
        };
        let (velocities, velocities_set) = if flags & FLAG_VELOCITIES != 0 {
            (take_f64(bytes, &mut off, n.checked_mul(3)?)?, true)
        } else {
            (vec![0.0; n.checked_mul(3)?], false)
        };
        let mass_mode = *bytes.get(off)?;
        off += 1;
        let masses = match mass_mode {
            1 => {
                let mass = take_f64(bytes, &mut off, 1)?[0];
                vec![mass; n]
            }
            0 => take_f64(bytes, &mut off, n)?,
            _ => return None,
        };
        let constraint_mode = *bytes.get(off)?;
        off += 1;
        let constraints = match constraint_mode {
            0 => vec![0u8; n.checked_mul(3)?],
            1 => take_bytes(bytes, &mut off, n.checked_mul(3)?)?,
            _ => return None,
        };
        let cell_v = take_f64(bytes, &mut off, 9)?;
        let mut cell = [0.0; 9];
        cell.copy_from_slice(&cell_v);
        let energy = take_f64(bytes, &mut off, 1)?[0];
        let energy_set = *bytes.get(off)? != 0;
        off += 1;
        let frame_index = take_u64(bytes, &mut off)?;
        let frame_index_set = *bytes.get(off)? != 0;
        off += 1;
        let pbc = [
            *bytes.get(off)? != 0,
            *bytes.get(off + 1)? != 0,
            *bytes.get(off + 2)? != 0,
        ];
        let pbc_set = *bytes.get(off + 3)? != 0;
        off += 4;
        let (symbol_runs, numbers) = read_symbol_runs(bytes, &mut off, n)?;
        if off != bytes.len() {
            return None;
        }
        if !numbers_match_runs(&symbol_runs, &numbers, n) {
            return None;
        }
        Some(Self {
            n_atoms: natoms,
            positions,
            forces,
            velocities,
            velocities_set,
            masses,
            numbers,
            constraints,
            cell,
            energy,
            energy_set,
            frame_index,
            frame_index_set,
            pbc,
            pbc_set,
            symbol_runs,
        })
    }
}

fn append_extended(out: &mut Vec<u8>, frame: &ConFrame) -> Result<()> {
    let n = frame.atom_data.len();
    if frame.masses.len() != n {
        return Err(Error::Message("cooked masses length".into()));
    }
    if n > 0 && masses_uniform(frame) {
        out.push(1);
        push_f64s(out, &[frame.masses.get_f64(0)]);
    } else if let Some(xs) = frame.masses.f64_slice().filter(|xs| xs.len() == n) {
        out.push(0);
        push_f64s(out, xs);
    } else {
        out.push(0);
        for i in 0..n {
            push_f64s(out, &[frame.masses.get_f64(i)]);
        }
    }
    let any_fixed = frame
        .atom_data
        .iter()
        .any(|atom| atom.fixed() != [false, false, false]);
    if any_fixed {
        out.push(1);
        for atom in &frame.atom_data {
            for flag in atom.fixed() {
                out.push(u8::from(flag));
            }
        }
    } else {
        out.push(0);
    }
    for row in frame.header.cell_matrix() {
        push_f64s(out, &row);
    }
    let energy = frame.header.energy().unwrap_or(0.0);
    push_f64s(out, &[energy]);
    out.push(u8::from(frame.header.energy().is_some()));
    let frame_index = frame.header.frame_index().unwrap_or(0);
    push_u64(out, frame_index);
    out.push(u8::from(frame.header.frame_index().is_some()));
    let pbc = frame.header.pbc().unwrap_or([false, false, false]);
    out.push(u8::from(pbc[0]));
    out.push(u8::from(pbc[1]));
    out.push(u8::from(pbc[2]));
    out.push(u8::from(frame.header.pbc().is_some()));
    let runs = symbol_runs(frame)?;
    let covered: u64 = runs.iter().map(|(_, count)| u64::from(*count)).sum();
    if covered != n as u64 {
        return Err(Error::Message(
            "cooked symbol runs do not cover the frame".into(),
        ));
    }
    out.extend_from_slice(&(runs.len() as u32).to_le_bytes());
    for (sym, count) in runs {
        let raw = sym.as_bytes();
        let len = u16::try_from(raw.len())
            .map_err(|_| Error::Message("symbol longer than a cooked run allows".into()))?;
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(raw);
    }
    Ok(())
}

fn masses_uniform(frame: &ConFrame) -> bool {
    let n = frame.atom_data.len();
    if n == 0 || frame.masses.len() != n {
        return false;
    }
    let first = frame.masses.get_f64(0).to_bits();
    if let Some(xs) = frame.masses.f64_slice().filter(|xs| xs.len() == n) {
        return xs.iter().all(|mass| mass.to_bits() == first);
    }
    (1..n).all(|i| frame.masses.get_f64(i).to_bits() == first)
}

fn symbol_runs(frame: &ConFrame) -> Result<Vec<(&str, u32)>> {
    if let Some(runs) = runs_matching_type_groups(frame) {
        return Ok(runs);
    }
    Ok(runs_from_atoms(frame))
}

/// Type-group runs only when every atom in the group has that symbol.
fn runs_matching_type_groups(frame: &ConFrame) -> Option<Vec<(&str, u32)>> {
    let n = frame.atom_data.len();
    let counts = &frame.header.natms_per_type;
    if counts.is_empty() || counts.contains(&0) {
        return None;
    }
    let declared: usize = counts.iter().sum();
    if declared != n {
        return None;
    }
    let mut runs = Vec::with_capacity(counts.len());
    let mut offset = 0usize;
    for &count in counts {
        let count_u = u32::try_from(count).ok()?;
        let end = offset.checked_add(count)?;
        let group = frame.atom_data.get(offset..end)?;
        let sym = group.first()?.symbol.as_ref();
        if group.iter().any(|atom| atom.symbol.as_ref() != sym) {
            return None;
        }
        runs.push((sym, count_u));
        offset = end;
    }
    Some(runs)
}

fn runs_from_atoms(frame: &ConFrame) -> Vec<(&str, u32)> {
    let mut runs: Vec<(&str, u32)> = Vec::new();
    for atom in &frame.atom_data {
        let sym = atom.symbol.as_ref();
        if let Some(last) = runs.last_mut() {
            if last.0 == sym {
                last.1 = last.1.saturating_add(1);
                continue;
            }
        }
        runs.push((sym, 1));
    }
    runs
}

fn push_f64s(out: &mut Vec<u8>, xs: &[f64]) {
    for value in xs {
        out.extend_from_slice(&value.to_le_bytes());
    }
}

fn push_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn take_f64(bytes: &[u8], off: &mut usize, n: usize) -> Option<Vec<f64>> {
    let nbytes = n.checked_mul(8)?;
    let end = off.checked_add(nbytes)?;
    if end > bytes.len() {
        return None;
    }
    let raw = &bytes[*off..end];
    *off = end;
    let mut out = Vec::with_capacity(n);
    for chunk in raw.as_chunks::<8>().0 {
        out.push(f64::from_le_bytes(*chunk));
    }
    Some(out)
}

fn take_u32(bytes: &[u8], off: &mut usize, n: usize) -> Option<Vec<u32>> {
    let nbytes = n.checked_mul(4)?;
    let end = off.checked_add(nbytes)?;
    if end > bytes.len() {
        return None;
    }
    let raw = &bytes[*off..end];
    *off = end;
    let mut out = Vec::with_capacity(n);
    for chunk in raw.as_chunks::<4>().0 {
        out.push(u32::from_le_bytes(*chunk));
    }
    Some(out)
}

fn take_u64(bytes: &[u8], off: &mut usize) -> Option<u64> {
    let end = off.checked_add(8)?;
    if end > bytes.len() {
        return None;
    }
    let raw: [u8; 8] = bytes[*off..end].try_into().ok()?;
    *off = end;
    Some(u64::from_le_bytes(raw))
}

type CookedSymbolRuns = Vec<(String, u32)>;

/// Symbol runs and the atomic numbers they imply.
///
/// Counts and byte lengths are checked against `n` and the bytes still
/// available before any per-atom buffer is grown.
fn read_symbol_runs(
    bytes: &[u8],
    off: &mut usize,
    n: usize,
) -> Option<(CookedSymbolRuns, Vec<u32>)> {
    let nruns = usize::try_from(take_u32(bytes, off, 1)?[0]).ok()?;
    let rest = bytes.len().saturating_sub(*off);
    // A run is a `u32` count, a `u16` length, and the symbol bytes.
    if nruns > rest / 6 {
        return None;
    }
    let mut symbol_runs = Vec::with_capacity(nruns);
    let mut covered = 0usize;
    for _ in 0..nruns {
        let count = take_u32(bytes, off, 1)?[0];
        let count_us = usize::try_from(count).ok()?;
        if count_us == 0 {
            return None;
        }
        let next = covered.checked_add(count_us)?;
        if next > n {
            return None;
        }
        if bytes.len().saturating_sub(*off) < 2 {
            return None;
        }
        let len = u16::from_le_bytes(bytes[*off..*off + 2].try_into().ok()?) as usize;
        *off += 2;
        if len > bytes.len().saturating_sub(*off) {
            return None;
        }
        let raw = bytes.get(*off..*off + len)?;
        *off += len;
        let sym = String::from_utf8(raw.to_vec()).ok()?;
        symbol_runs.push((sym, count));
        covered = next;
    }
    if covered != n {
        return None;
    }
    let mut numbers = Vec::with_capacity(n);
    for (sym, count) in &symbol_runs {
        let z = atomic_number(sym);
        numbers.extend(std::iter::repeat_n(z, *count as usize));
    }
    Some((symbol_runs, numbers))
}

fn atomic_number(sym: &str) -> u32 {
    u32::try_from(readcon_core::helpers::symbol_to_atomic_number(sym)).unwrap_or(0)
}

fn numbers_match_runs(runs: &[(String, u32)], numbers: &[u32], n: usize) -> bool {
    if numbers.len() != n {
        return false;
    }
    let mut idx = 0usize;
    for (sym, count) in runs {
        let z = atomic_number(sym);
        let count_us = *count as usize;
        if idx + count_us > numbers.len() {
            return false;
        }
        if numbers[idx..idx + count_us].iter().any(|got| *got != z) {
            return false;
        }
        idx += count_us;
    }
    idx == n
}

fn take_bytes(bytes: &[u8], off: &mut usize, n: usize) -> Option<Vec<u8>> {
    let end = off.checked_add(n)?;
    let raw = bytes.get(*off..end)?;
    *off = end;
    Some(raw.to_vec())
}

/// Length-prefixed RCSO blobs for one collective on the caller comm.
/// Grain: many frames per Bcast (ADIOS BP5 `MinDeferredSize` is 4 MiB).
pub const BATCH_MAGIC: &[u8; 4] = b"RCSB";
pub const BATCH_VERSION: u32 = 1;

pub fn encode_batch(blobs: &[Vec<u8>]) -> Result<Vec<u8>> {
    if blobs.len() > u32::MAX as usize {
        return Err(Error::Message("too many frames in pack batch".into()));
    }
    let mut out = Vec::new();
    out.extend_from_slice(BATCH_MAGIC);
    out.extend_from_slice(&BATCH_VERSION.to_le_bytes());
    out.extend_from_slice(&(blobs.len() as u32).to_le_bytes());
    for b in blobs {
        if b.len() > u32::MAX as usize {
            return Err(Error::Message("RCSO blob exceeds u32 length".into()));
        }
        out.extend_from_slice(&(b.len() as u32).to_le_bytes());
        out.extend_from_slice(b);
    }
    Ok(out)
}

#[cfg(any(feature = "capi", feature = "python", test))]
pub fn decode_batch(bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
    if bytes.len() < 12 {
        return Err(Error::Message("RCSB truncated header".into()));
    }
    if &bytes[0..4] != BATCH_MAGIC {
        return Err(Error::Message("RCSB bad magic".into()));
    }
    let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if version != BATCH_VERSION {
        return Err(Error::Message(format!(
            "RCSB unsupported version {version}"
        )));
    }
    let n = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let mut off = 12usize;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        if off + 4 > bytes.len() {
            return Err(Error::Message("RCSB truncated length".into()));
        }
        let ln = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
        off += 4;
        if off + ln > bytes.len() {
            return Err(Error::Message("RCSB truncated blob".into()));
        }
        out.push(bytes[off..off + ln].to_vec());
        off += ln;
    }
    Ok(out)
}

fn read_vec3_block(bytes: &[u8], n: usize) -> Result<Vec<[f64; 3]>> {
    let mut out = Vec::with_capacity(n);
    let mut i = 0;
    for _ in 0..n {
        let mut row = [0.0f64; 3];
        for slot in &mut row {
            let start = i;
            let end = start + 8;
            if end > bytes.len() {
                return Err(Error::Message("cooked SoA short block".into()));
            }
            *slot = f64::from_le_bytes(bytes[start..end].try_into().unwrap());
            i = end;
        }
        out.push(row);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use readcon_core::iterators::ConFrameIterator;
    use std::path::PathBuf;

    fn fixture(name: &str) -> String {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("resources/test")
            .join(name);
        std::fs::read_to_string(p).unwrap()
    }

    #[test]
    fn encode_decode_positions_fixture() {
        let text = fixture("tiny_cuh2.con");
        let fr = ConFrameIterator::new(&text).next().unwrap().unwrap();
        let bytes = CookedSoa::encode_frame(&fr).unwrap();
        assert!(bytes.len() > HEADER_LEN);
        let cooked = CookedSoa::decode(&bytes).unwrap();
        assert_eq!(cooked.natoms as usize, fr.atom_data.len());
        let coords: Vec<_> = (0..fr.atom_data.len()).map(|i| fr.xyz_at(i)).collect();
        assert_eq!(cooked.positions, coords);
        assert!(cooked.forces.is_none());
    }

    #[test]
    fn encode_decode_forces_fixture() {
        let text = fixture("tiny_cuh2_forces.con");
        let fr = ConFrameIterator::new(&text).next().unwrap().unwrap();
        let bytes = CookedSoa::encode_frame(&fr).unwrap();
        let cooked = CookedSoa::decode(&bytes).unwrap();
        assert!(cooked.forces.is_some());
        let forces = cooked.forces.as_ref().unwrap();
        for (i, a) in fr.atom_data.iter().enumerate() {
            assert_eq!(cooked.positions[i], fr.xyz_at(i));
            if let Some(f) = a.force() {
                assert_eq!(forces[i], f);
            }
        }
    }

    #[test]
    fn encode_decode_velocities_fixture() {
        let text = fixture("tiny_cuh2_vel_forces.con");
        let fr = ConFrameIterator::new(&text).next().unwrap().unwrap();
        let bytes = CookedSoa::encode_frame(&fr).unwrap();
        let cooked = CookedSoa::decode(&bytes).unwrap();
        assert!(cooked.forces.is_some());
        assert!(cooked.velocities.is_some());
        let forces = cooked.forces.as_ref().unwrap();
        let vels = cooked.velocities.as_ref().unwrap();
        for (i, a) in fr.atom_data.iter().enumerate() {
            assert_eq!(cooked.positions[i], fr.xyz_at(i));
            if let Some(f) = a.force() {
                assert_eq!(forces[i], f);
            }
            if let Some(v) = a.velocity() {
                assert_eq!(vels[i], v);
            }
        }
        assert!((vels[0][0] - 0.001234).abs() < 1e-12);
        assert!((forces[0][0] - 0.123456).abs() < 1e-12);
    }

    #[test]
    fn extended_blocks_roundtrip_and_legacy_prefix_does_not() {
        let text = fixture("tiny_cuh2_vel_forces.con");
        let fr = ConFrameIterator::new(&text).next().unwrap().unwrap();
        let bytes = CookedSoa::encode_frame(&fr).unwrap();
        let cooked = CookedSoa::decode(&bytes).unwrap();
        assert_eq!(cooked.positions.len(), fr.atom_data.len());
        let full = MaterializedFrame::from_blob(&bytes).expect("extended blocks");
        assert_eq!(full.n_atoms as usize, fr.atom_data.len());
        assert!(full.velocities_set);
        assert!(!full.forces.is_empty());
        assert!(full.energy_set);
        assert_eq!(full.energy, fr.header.energy().unwrap());
        let cell = fr.header.cell_matrix();
        for (row, line) in cell.iter().enumerate() {
            for (col, value) in line.iter().enumerate() {
                assert_eq!(full.cell[row * 3 + col], *value);
            }
        }
        let mut symbols = Vec::new();
        for (sym, count) in &full.symbol_runs {
            for _ in 0..*count {
                symbols.push(sym.as_str());
            }
        }
        for (i, atom) in fr.atom_data.iter().enumerate() {
            assert_eq!(symbols[i], atom.symbol.as_ref());
            assert_eq!(full.positions[3 * i], fr.x_at(i));
            assert_eq!(full.masses[i], fr.masses.get_f64(i));
        }
        let legacy = numeric_only_blob(&bytes).unwrap();
        assert!(MaterializedFrame::from_blob(&legacy).is_none());
        let numeric = CookedSoa::decode(&legacy).unwrap();
        assert_eq!(numeric.positions, cooked.positions);
        assert!(numeric.forces.is_some());
        assert!(numeric.velocities.is_some());
    }

    fn species_tail(blob: &[u8]) -> usize {
        let needle = {
            let mut n = Vec::new();
            n.extend_from_slice(&2u32.to_le_bytes());
            n.extend_from_slice(&2u32.to_le_bytes());
            n.extend_from_slice(&2u16.to_le_bytes());
            n.extend_from_slice(b"Cu");
            n
        };
        blob.windows(needle.len())
            .rposition(|window| window == needle.as_slice())
            .expect("Cu run")
    }

    #[test]
    fn shortened_symbol_run_is_rejected() {
        let text = fixture("tiny_cuh2.con");
        let fr = ConFrameIterator::new(&text).next().unwrap().unwrap();
        let mut bytes = CookedSoa::encode_frame(&fr).unwrap();
        let good = MaterializedFrame::from_blob(&bytes).unwrap();
        assert_eq!(
            good.symbol_runs,
            vec![("Cu".to_string(), 2), ("H".to_string(), 2)]
        );
        assert_eq!(good.numbers, vec![29, 29, 1, 1]);
        let at = species_tail(&bytes);
        bytes[at..at + 4].copy_from_slice(&1u32.to_le_bytes());
        bytes[at + 4..at + 8].copy_from_slice(&4u32.to_le_bytes());
        assert!(MaterializedFrame::from_blob(&bytes).is_none());
    }

    #[test]
    fn trailing_garbage_and_huge_run_count_are_rejected() {
        let text = fixture("tiny_cuh2.con");
        let fr = ConFrameIterator::new(&text).next().unwrap().unwrap();
        let bytes = CookedSoa::encode_frame(&fr).unwrap();
        let mut garbage = bytes.clone();
        garbage.push(0xab);
        assert!(MaterializedFrame::from_blob(&garbage).is_none());
        let at = species_tail(&bytes);
        let mut huge = bytes;
        huge[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(MaterializedFrame::from_blob(&huge).is_none());
    }

    #[test]
    fn frame_index_past_f64_mantissa_is_exact() {
        let text = fixture("tiny_cuh2.con");
        let mut fr = ConFrameIterator::new(&text).next().unwrap().unwrap();
        let big = (1u64 << 53) + 3;
        assert_ne!(big as f64 as u64, big);
        fr.header.set_frame_index(big);
        let bytes = CookedSoa::encode_frame(&fr).unwrap();
        let full = MaterializedFrame::from_blob(&bytes).unwrap();
        assert!(full.frame_index_set);
        assert_eq!(full.frame_index, big);
    }

    #[test]
    fn symbol_runs_follow_atoms_when_type_groups_disagree() {
        let text = fixture("tiny_cuh2.con");
        let mut fr = ConFrameIterator::new(&text).next().unwrap().unwrap();
        assert!(fr.header.natms_per_type.len() >= 2);
        fr.atom_data[1].symbol = std::sync::Arc::<str>::from("H");
        let bytes = CookedSoa::encode_frame(&fr).unwrap();
        let full = MaterializedFrame::from_blob(&bytes).unwrap();
        let mut symbols = Vec::new();
        for (sym, count) in &full.symbol_runs {
            for _ in 0..*count {
                symbols.push(sym.clone());
            }
        }
        let expect: Vec<String> = fr
            .atom_data
            .iter()
            .map(|atom| atom.symbol.to_string())
            .collect();
        assert_eq!(symbols, expect);
        assert_ne!(
            full.symbol_runs,
            vec![("Cu".to_string(), 2), ("H".to_string(), 2)]
        );
    }

    #[test]
    fn bad_magic_rejected() {
        assert!(CookedSoa::decode(b"XXXX").is_err());
        assert!(CookedSoa::try_decode(b"XXXX").is_none());
    }

    #[test]
    fn rcsb_batch_roundtrip() {
        let a = vec![1u8, 2, 3];
        let b = vec![4u8, 5];
        let enc = encode_batch(&[a.clone(), b.clone()]).unwrap();
        let dec = decode_batch(&enc).unwrap();
        assert_eq!(dec, vec![a, b]);
        assert!(decode_batch(&enc[..8]).is_err());
    }
}
