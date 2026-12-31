use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use heed::types::{Bytes, Str, Unit};
use heed::{CompactionOption, Database, Env, EnvFlags, EnvOpenOptions, RwTxn};
use readcon_core::export_xyz::write_frame_extxyz;
use readcon_core::iterators::ConFrameIterator;
use readcon_core::types::ConFrame;
use readcon_core::writer::{ConFrameWriter, FloatFormat};
use serde::{Deserialize, Serialize};

use crate::catalog::{Clock, SystemClock};
use crate::error::{Error, Result};
use crate::frame_scalars::{
    frame_cell_volume, frame_charge, frame_frame_index, frame_magmom, frame_neb_band,
    frame_neb_bead, frame_pbc_mask, frame_time, frame_timestep, frame_total_mass,
};
use crate::keys::{
    composition_formula, elem_count_key, elem_count_symbol_prefix, energy_bin_key, flag_key,
    fmax_bin_key, formula_key, formula_prefix, hash_frame_bytes, mass_bin_key, meta_scalar_key,
    natoms_key, ordered_f64_bits, parse_elem_count_key, pbc_key, pbc_mask_from_bools, symbol_key,
    symbol_prefix, topo_key, topo_prefix, volume_bin_key, ContentHash, FrameKey, TrajId,
    FLAG_HAS_ENERGY, FLAG_HAS_FORCES, FLAG_HAS_VELOCITIES, META_CHARGE, META_FRAME_INDEX,
    META_MAGMOM, META_NEB_BAND, META_NEB_BEAD, META_TIME, META_TIMESTEP,
};
use crate::select::Select;
use crate::topology::{
    fingerprint_con_bytes, mixed_topo_error, normalize_topo_hex, resolve_seams_binary,
    run_seams_fingerprint, AnnotateTopologyOpts, TopologyParams,
};

/// Default LMDB map size (2 GiB) when neither the caller nor
/// [`MAP_SIZE_ENV`] asks for more. The map is address space, not disk:
/// `data.mdb` only grows as pages are written.
pub const DEFAULT_MAP_SIZE: usize = 2 * 1024 * 1024 * 1024;
/// Environment variable that overrides [`DEFAULT_MAP_SIZE`]. Accepts a byte
/// count with an optional `K`, `M`, `G` or `T` suffix (powers of 1024).
pub const MAP_SIZE_ENV: &str = "READCON_DB_MAP_SIZE";
/// Map sizes are rounded up to a multiple of this (1 MiB, a multiple of
/// every LMDB page size in use).
const MAP_ALIGN: usize = 1 << 20;
/// How many times a write transaction may grow the map and start over
/// after `MDB_MAP_FULL`. Each attempt at least doubles the map.
const MAP_GROW_RETRIES: u32 = 8;

/// Parse a map size such as `8G`, `512M` or `1073741824`.
pub fn parse_map_size(s: &str) -> Option<usize> {
    let s = s.trim();
    let (num, mul) = match s.as_bytes().last()? {
        b'k' | b'K' => (&s[..s.len() - 1], 1usize << 10),
        b'm' | b'M' => (&s[..s.len() - 1], 1 << 20),
        b'g' | b'G' => (&s[..s.len() - 1], 1 << 30),
        b't' | b'T' => (&s[..s.len() - 1], 1 << 40),
        _ => (s, 1),
    };
    num.trim()
        .parse::<usize>()
        .ok()?
        .checked_mul(mul)
        .filter(|&n| n > 0)
}

fn align_map(n: usize) -> usize {
    n.div_ceil(MAP_ALIGN).saturating_mul(MAP_ALIGN)
}

/// Map size for opening `path`: the request, else [`MAP_SIZE_ENV`], else
/// [`DEFAULT_MAP_SIZE`]; never less than twice an existing `data.mdb`, so a
/// corpus that already outgrew the default keeps room to append.
fn initial_map_size(path: &Path, requested: Option<usize>) -> Result<usize> {
    let base = match requested {
        Some(n) => n,
        None => match std::env::var(MAP_SIZE_ENV) {
            Ok(v) => parse_map_size(&v).ok_or_else(|| {
                Error::Message(format!("{MAP_SIZE_ENV}={v:?} is not a byte count"))
            })?,
            Err(_) => DEFAULT_MAP_SIZE,
        },
    };
    let used = fs::metadata(path.join("data.mdb"))
        .map(|m| m.len() as usize)
        .unwrap_or(0);
    Ok(align_map(base.max(used.saturating_mul(2))))
}
const MAX_DBS: u32 = 48;
/// LMDB multi-process reader slots (analysis farms / concurrent CLI processes).
/// Classic embedded SOTA: one writer, many readers across OS processes sharing the mmap
/// (Gray/Reuter MVCC; LMDB design notes — not a cluster consensus protocol).
const MAX_READERS: u32 = 512;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
/// Metadata stored for one trajectory.
pub struct TrajMeta {
    /// Frames committed for this trajectory.
    pub n_frames: u32,
    /// Caller-supplied source label from the ingest that created the trajectory.
    pub source: String,
    #[serde(default)]
    /// Cutoff in angstrom recorded by the last topology annotation.
    pub topo_cutoff: Option<f64>,
    #[serde(default)]
    /// Graph mode recorded by the last topology annotation.
    pub topo_graph: Option<String>,
    #[serde(default)]
    /// Hop count recorded by the last topology annotation.
    pub topo_hops: Option<u32>,
    #[serde(default)]
    /// Fingerprint method recorded by the last topology annotation.
    pub topo_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Caller-defined JSON object describing the whole trajectory (for
    /// example the summary of the run that produced it). Absent until
    /// [`ConCorpus::set_trajectory_metadata`] writes it; appends keep it.
    pub metadata: Option<serde_json::Value>,
}

impl TrajMeta {
    fn topo_params(&self) -> TopologyParams {
        TopologyParams {
            cutoff: self.topo_cutoff,
            graph: self.topo_graph.clone(),
            hops: self.topo_hops,
            method: self.topo_method.clone(),
        }
    }

    fn has_topo(&self) -> bool {
        !self.topo_params().is_empty()
    }

    fn stamp_topo(&mut self, cutoff: f64, graph: &str, hops: u32, method: &str) {
        self.topo_cutoff = Some(cutoff);
        self.topo_graph = Some(graph.to_owned());
        self.topo_hops = Some(hops);
        self.topo_method = Some(method.to_owned());
    }
}

/// All secondary index keys precomputed **outside** exclusive write_txn (commit = puts only).
struct PreparedIndexPuts {
    fk: FrameKey,
    /// Bytes written to `frames` (tagged zstd, or the UTF-8 when compression is off or does not shrink).
    stored: Vec<u8>,
    /// xxh3-128 of the CON UTF-8, computed before compression.
    hash: [u8; 16],
    natoms_k: [u8; 16],
    symbol_keys: Vec<Vec<u8>>,
    elem_count_keys: Vec<Vec<u8>>,
    formula_k: Option<Vec<u8>>,
    energy_k: Option<[u8; 20]>,
    fmax_k: Option<[u8; 20]>,
    mass_k: Option<[u8; 20]>,
    volume_k: Option<[u8; 20]>,
    pbc_k: Option<[u8; 13]>,
    flag_keys: Vec<[u8; 13]>,
    meta_keys: Vec<[u8; 21]>,
}

/// One LMDB environment. The directory holds `data.mdb` and `lock.mdb`.
pub struct ConCorpus {
    path: PathBuf,
    env: Env,
    pub(crate) readonly: bool,
    /// Shared by read transactions, exclusive for a write transaction or a
    /// resize. LMDB requires that this process hold no transaction while the
    /// map grows, so the write guard stays held across the abort and the
    /// `resize` call.
    txn_gate: RwLock<()>,
    frames: Database<Bytes, Bytes>,
    /// When false, new frames are stored as raw UTF-8. Existing tagged values still decode.
    compress_frames: AtomicBool,
    traj_meta: Database<Bytes, Str>,
    idx_natoms: Database<Bytes, Unit>,
    idx_symbol: Database<Bytes, Unit>,
    idx_energy: Database<Bytes, Unit>,
    idx_flags: Database<Bytes, Unit>,
    /// Per-element atom counts: symbol ‖ 0xff ‖ BE count ‖ FrameKey
    idx_elem_count: Database<Bytes, Unit>,
    /// Canonical formula ‖ 0xff ‖ FrameKey
    idx_formula: Database<Bytes, Unit>,
    /// Ordered max force magnitude (forces present only)
    idx_fmax: Database<Bytes, Unit>,
    idx_mass: Database<Bytes, Unit>,
    idx_volume: Database<Bytes, Unit>,
    /// PBC mask (metadata present only)
    idx_pbc: Database<Bytes, Unit>,
    /// Meta scalars: channel || ord(value) || FrameKey
    idx_meta: Database<Bytes, Unit>,
    frame_by_hash: Database<Bytes, Bytes>,
    hash_by_frame: Database<Bytes, Bytes>,
    /// Optional derived SoA numerics (`FrameKey` → cooked bytes). Not authoritative.
    frames_soa: Database<Bytes, Bytes>,
    /// Optional topology HEX ‖ 0xff ‖ FrameKey. Missing on readonly of older corpora.
    idx_topo: Option<Database<Bytes, Unit>>,
    /// Optional FrameKey → HEX. Authority for a matching `reindex` rebuild.
    topo_by_frame: Option<Database<Bytes, Bytes>>,
    /// Optional version ‖ canonical hash ‖ FrameKey. Missing on a readonly
    /// open of a corpus that was never indexed.
    idx_canon: Option<Database<Bytes, Unit>>,
    /// Optional FrameKey → version ‖ canonical hash ‖ content hash.
    canon_by_frame: Option<Database<Bytes, Bytes>>,
    /// Opaque records keyed by namespace, subject, and fingerprint.
    pub(crate) catalog_records: Option<Database<Bytes, Bytes>>,
    /// Namespaced work claims and their completion state.
    pub(crate) work_claims: Option<Database<Bytes, Bytes>>,
    /// Wall clock for claim leases; the host clock unless replaced.
    pub(crate) clock: Arc<dyn Clock>,
}

fn frame_has_forces(frame: &ConFrame) -> bool {
    readcon_core::index_proj::frame_has_forces(frame)
}

fn frame_has_velocities(frame: &ConFrame) -> bool {
    readcon_core::index_proj::frame_has_velocities(frame)
}

fn frame_energy(frame: &ConFrame) -> Option<f64> {
    readcon_core::index_proj::finite_energy(frame)
}

/// Euclidean max ||F_i|| over atoms with force data; None if no forces.
pub fn frame_fmax(frame: &ConFrame) -> Option<f64> {
    readcon_core::index_proj::frame_fmax(frame)
}

fn frame_species(frame: &ConFrame) -> Vec<(String, u32)> {
    readcon_core::index_proj::frame_species_counts(frame)
}

/// Chunk bounds are a function of the input length only (D10 wave thread rule).
fn ingest_chunk_bounds(n: usize) -> Vec<(usize, usize)> {
    if n == 0 {
        return Vec::new();
    }
    let chunk = (n / 8).max(1);
    let mut bounds = Vec::new();
    let mut i = 0;
    while i < n {
        let j = (i + chunk).min(n);
        bounds.push((i, j));
        i = j;
    }
    bounds
}

fn ingest_thread_count() -> usize {
    match std::env::var("RAYON_NUM_THREADS") {
        Ok(raw) => raw.parse::<usize>().unwrap_or(1).max(1),
        Err(_) => std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
    }
}

/// A read transaction plus the shared lock that keeps a resize from starting
/// while it is open. `txn` is declared first so it is dropped first.
pub(crate) struct HeldRead<'a> {
    txn: heed::RoTxn<'a>,
    _guard: RwLockReadGuard<'a, ()>,
}

impl<'a> std::ops::Deref for HeldRead<'a> {
    type Target = heed::RoTxn<'a>;

    fn deref(&self) -> &Self::Target {
        &self.txn
    }
}

fn heed_map_full(err: &heed::Error) -> bool {
    matches!(err, heed::Error::Mdb(heed::MdbError::MapFull))
}

fn is_map_full(err: &Error) -> bool {
    matches!(err, Error::Heed(e) if heed_map_full(e))
}

fn count_entries(db: Database<Bytes, Bytes>, txn: &heed::RoTxn<'_>) -> Result<usize> {
    let mut n = 0usize;
    for item in db.iter(txn)? {
        let _ = item?;
        n += 1;
    }
    Ok(n)
}

fn prepared_bytes(prepared: &[PreparedIndexPuts]) -> usize {
    prepared
        .iter()
        .fold(0usize, |n, p| n.saturating_add(p.stored.len()))
}

/// `3 * n` row-major doubles from `frame.positions`.
///
/// `f64_rows3` is the column allocation when it is float64, three columns,
/// and row-major. Anything else is read one row at a time, which is the
/// `x_at` / `y_at` / `z_at` path.
fn positions_column_f64(frame: &ConFrame) -> Vec<f64> {
    let n = frame.atom_data.len();
    let need = n.saturating_mul(3);
    if let Some(rows) = frame.positions.f64_rows3() {
        if rows.len() == need {
            return rows.to_vec();
        }
    }
    let mut out = Vec::with_capacity(need);
    for i in 0..n {
        out.extend_from_slice(&frame.xyz_at(i));
    }
    out
}

/// Arrays for one trajectory, each frame concatenated in index order.
#[derive(Clone, Debug, Default)]
pub struct MaterializedRead {
    /// Frame count.
    pub n_frames: u32,
    /// Atoms in every frame. Zero when the read is empty.
    pub n_atoms: u32,
    /// Row-major coordinates, `n_frames * n_atoms * 3`.
    pub positions: Vec<f64>,
    /// Row-major forces. Empty when [`Self::forces_set`] is false.
    pub forces: Vec<f64>,
    /// True when every frame stored forces.
    pub forces_set: bool,
    /// Row-major velocities. Zeros where a frame stored none.
    pub velocities: Vec<f64>,
    /// True when every frame stored velocities.
    pub velocities_set: bool,
    /// Per-atom masses, `n_frames * n_atoms`.
    pub masses: Vec<f64>,
    /// Atomic numbers, `n_frames * n_atoms`.
    pub numbers: Vec<u32>,
    /// Fixed mask, `n_frames * n_atoms * 3` bytes. 1 marks a fixed axis.
    pub constraints: Vec<u8>,
    /// Row-major 3×3 cells, `n_frames * 9`.
    pub cells: Vec<f64>,
    /// One energy per frame. Zero when that frame stored none.
    pub energy: Vec<f64>,
    /// Whether that frame stored an energy.
    pub energy_set: Vec<bool>,
    /// One frame index per frame. Zero when that frame stored none.
    /// An integer, so a value past 2^53 is exact.
    pub frame_index: Vec<u64>,
    /// Whether that frame stored a frame index.
    pub frame_index_set: Vec<bool>,
    /// Periodic flags, three per frame.
    pub pbc: Vec<bool>,
    /// Whether that frame stored a `pbc` key.
    pub pbc_set: Vec<bool>,
    /// Symbol runs, one list per frame, in file order.
    pub symbol_runs: Vec<Vec<(String, u32)>>,
}

fn materialized_from_text(text: &str) -> Result<crate::cooked_soa::MaterializedFrame> {
    let frame = ConFrameIterator::new(text)
        .next()
        .ok_or_else(|| Error::Parse("stored frame is empty".into()))?
        .map_err(|e| Error::Parse(e.to_string()))?;
    let blob = crate::cooked_soa::CookedSoa::encode_frame(&frame)?;
    crate::cooked_soa::MaterializedFrame::from_blob(&blob)
        .ok_or_else(|| Error::Message("cooked frame is missing its arrays".into()))
}

impl ConCorpus {
    /// Create or open a corpus at `path` with the default map size.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, false, None)
    }

    /// Write-open an existing corpus. Does not mkdir or mint `data.mdb`.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if !path.join("data.mdb").is_file() {
            return Err(Error::Message(format!(
                "not a corpus directory (missing data.mdb): {}",
                path.display()
            )));
        }
        Self::open_with(path, false, None)
    }

    /// Open or create a writable corpus with an explicit LMDB map size in
    /// bytes. This replaces the `READCON_DB_MAP_SIZE` environment variable
    /// and the built-in default. The map is still at least twice an existing
    /// `data.mdb`.
    pub fn open_with_map_size(path: impl AsRef<Path>, map_size: usize) -> Result<Self> {
        Self::open_with(path, false, Some(map_size))
    }

    /// Current LMDB map size in bytes.
    pub fn map_size(&self) -> usize {
        self.env.info().map_size
    }

    fn read_guard(&self) -> RwLockReadGuard<'_, ()> {
        self.txn_gate.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_guard(&self) -> RwLockWriteGuard<'_, ()> {
        self.txn_gate.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Read transaction. The guard is held until the transaction is dropped,
    /// so a resize (which takes the write side) waits for it.
    pub(crate) fn read_txn(&self) -> Result<HeldRead<'_>> {
        let guard = self.read_guard();
        let txn = self.env.read_txn()?;
        Ok(HeldRead { txn, _guard: guard })
    }

    fn used_bytes(&self) -> usize {
        fs::metadata(self.path.join("data.mdb"))
            .map(|m| m.len() as usize)
            .unwrap_or(0)
    }

    /// Grow after `MDB_MAP_FULL`. Caller holds the write side of [`Self::txn_gate`]
    /// and has dropped every transaction.
    fn grow_after_map_full(&self, input_bytes: usize) -> Result<()> {
        let cur = self.map_size();
        let used_plus = self.used_bytes().saturating_add(input_bytes);
        let mut want = align_map(cur.saturating_mul(2).max(used_plus));
        if want <= cur {
            want = align_map(cur.saturating_add(MAP_ALIGN));
        }
        // SAFETY: the write guard is held and the failed transaction was dropped,
        // so this process has no open transaction.
        unsafe { self.env.resize(want)? };
        Ok(())
    }

    /// Run `body` in one write transaction. On `MDB_MAP_FULL`, abort it, grow
    /// the map, and retry the whole transaction up to [`MAP_GROW_RETRIES`]
    /// times. `input_bytes` is the payload size used when choosing the new map.
    pub(crate) fn with_write<T>(
        &self,
        input_bytes: usize,
        mut body: impl FnMut(&mut RwTxn<'_>) -> Result<T>,
    ) -> Result<T> {
        let _guard = self.write_guard();
        // Grow before the transaction when the payload clearly cannot fit,
        // so a large serial write does not fill the map and redo its work.
        // Pages written also carry index keys and B-tree overhead, hence 2x.
        let need = self
            .used_bytes()
            .saturating_add(input_bytes.saturating_mul(2));
        let cur = self.map_size();
        if need > cur {
            let want = align_map(need.max(cur.saturating_mul(2)));
            // SAFETY: the write guard is held and no transaction is open.
            unsafe { self.env.resize(want)? };
        }
        let mut last = Error::Message("LMDB map stayed full after growing it".into());
        for _ in 0..MAP_GROW_RETRIES {
            let mut wtxn = match self.env.write_txn() {
                Ok(txn) => txn,
                Err(e) if heed_map_full(&e) => {
                    last = Error::Heed(e);
                    self.grow_after_map_full(input_bytes)?;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            match body(&mut wtxn) {
                Ok(value) => match wtxn.commit() {
                    Ok(()) => return Ok(value),
                    // `commit` consumes the transaction. LMDB frees it even
                    // when the commit fails, so the map can grow immediately.
                    Err(e) if heed_map_full(&e) => {
                        last = Error::Heed(e);
                        self.grow_after_map_full(input_bytes)?;
                    }
                    Err(e) => return Err(e.into()),
                },
                Err(e) if is_map_full(&e) => {
                    drop(wtxn);
                    last = e;
                    self.grow_after_map_full(input_bytes)?;
                }
                Err(e) => return Err(e),
            }
        }
        Err(last)
    }

    /// Grow the map so at least `extra_bytes` fit beyond the pages already
    /// used. Never shrinks. Returns the resulting map size.
    ///
    /// The write side of the transaction lock is held across the resize, so
    /// no transaction from this process is open. The MPI ingest calls it on
    /// each writer rank with the input size before its first batch.
    pub fn reserve_map(&self, extra_bytes: usize) -> Result<usize> {
        let _guard = self.write_guard();
        let want = align_map(self.used_bytes().saturating_add(extra_bytes));
        if want > self.map_size() {
            // SAFETY: write guard is held and this method opens no transaction.
            unsafe { self.env.resize(want)? };
        }
        Ok(self.map_size())
    }

    /// Open an existing corpus with `MDB_RDONLY`. No mkdir, no write txn.
    /// MPI workers that only *read* should use this — or, better, rank 0
    /// of the *caller* communicator [`Self::pack_frame`] and `MPI_Bcast`
    /// on that same handle so other ranks never open LMDB. Never
    /// initialize MPI here; the host (LAMMPS, mpi4py) already did.
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, true, None)
    }

    fn open_with(path: impl AsRef<Path>, readonly: bool, map_size: Option<usize>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if path.join("shards.json").is_file() {
            return Err(Error::Message(format!(
                "refusing to open a sharded root as a single-env corpus: {}",
                path.display()
            )));
        }
        if readonly {
            if !path.join("data.mdb").is_file() {
                return Err(Error::Message(format!(
                    "readonly open: {} is not a corpus directory",
                    path.display()
                )));
            }
        } else {
            reject_remote_lmdb_path(&path)?;
            fs::create_dir_all(&path)?;
        }
        let mut opts = EnvOpenOptions::new();
        opts.map_size(initial_map_size(&path, map_size)?);
        opts.max_dbs(MAX_DBS);
        opts.max_readers(MAX_READERS);
        if readonly {
            // heed 0.21: MDB_RDONLY via EnvFlags, not a builder method.
            unsafe {
                opts.flags(EnvFlags::READ_ONLY);
            }
        }
        let env = unsafe { opts.open(&path)? };

        if readonly {
            let rtxn = env.read_txn()?;
            let missing =
                |name: &str| Error::Message(format!("readonly open: missing database {name}"));
            let frames = env
                .open_database(&rtxn, Some("frames"))?
                .ok_or_else(|| missing("frames"))?;
            let traj_meta = env
                .open_database(&rtxn, Some("traj_meta"))?
                .ok_or_else(|| missing("traj_meta"))?;
            let idx_natoms = env
                .open_database(&rtxn, Some("idx_natoms"))?
                .ok_or_else(|| missing("idx_natoms"))?;
            let idx_symbol = env
                .open_database(&rtxn, Some("idx_symbol"))?
                .ok_or_else(|| missing("idx_symbol"))?;
            let idx_energy = env
                .open_database(&rtxn, Some("idx_energy"))?
                .ok_or_else(|| missing("idx_energy"))?;
            let idx_flags = env
                .open_database(&rtxn, Some("idx_flags"))?
                .ok_or_else(|| missing("idx_flags"))?;
            let idx_elem_count = env
                .open_database(&rtxn, Some("idx_elem_count"))?
                .ok_or_else(|| missing("idx_elem_count"))?;
            let idx_formula = env
                .open_database(&rtxn, Some("idx_formula"))?
                .ok_or_else(|| missing("idx_formula"))?;
            let idx_fmax = env
                .open_database(&rtxn, Some("idx_fmax"))?
                .ok_or_else(|| missing("idx_fmax"))?;
            let idx_mass = env
                .open_database(&rtxn, Some("idx_mass"))?
                .ok_or_else(|| missing("idx_mass"))?;
            let idx_volume = env
                .open_database(&rtxn, Some("idx_volume"))?
                .ok_or_else(|| missing("idx_volume"))?;
            let idx_pbc = env
                .open_database(&rtxn, Some("idx_pbc"))?
                .ok_or_else(|| missing("idx_pbc"))?;
            let idx_meta = env
                .open_database(&rtxn, Some("idx_meta"))?
                .ok_or_else(|| missing("idx_meta"))?;
            let frame_by_hash = env
                .open_database(&rtxn, Some("frame_by_hash"))?
                .ok_or_else(|| missing("frame_by_hash"))?;
            let hash_by_frame = env
                .open_database(&rtxn, Some("hash_by_frame"))?
                .ok_or_else(|| missing("hash_by_frame"))?;
            let frames_soa = env
                .open_database(&rtxn, Some("frames_soa"))?
                .ok_or_else(|| missing("frames_soa"))?;
            // Older corpora lack these; treat a missing index as empty.
            let idx_topo = env.open_database(&rtxn, Some("idx_topo"))?;
            let topo_by_frame = env.open_database(&rtxn, Some("topo_by_frame"))?;
            let idx_canon = env.open_database(&rtxn, Some("idx_canon"))?;
            let canon_by_frame = env.open_database(&rtxn, Some("canon_by_frame"))?;
            let catalog_records = env.open_database(&rtxn, Some("catalog_records"))?;
            let work_claims = env.open_database(&rtxn, Some("work_claims"))?;
            // heed: uncommitted open_database txn → EINVAL on the next RoTxn.
            rtxn.commit()?;
            return Ok(Self {
                path,
                env,
                readonly: true,
                txn_gate: RwLock::new(()),
                frames,
                compress_frames: AtomicBool::new(true),
                traj_meta,
                idx_natoms,
                idx_symbol,
                idx_energy,
                idx_flags,
                idx_elem_count,
                idx_formula,
                idx_fmax,
                idx_mass,
                idx_volume,
                idx_pbc,
                idx_meta,
                frame_by_hash,
                hash_by_frame,
                frames_soa,
                idx_topo,
                topo_by_frame,
                idx_canon,
                canon_by_frame,
                catalog_records,
                work_claims,
                clock: Arc::new(SystemClock),
            });
        }

        let mut wtxn = env.write_txn()?;
        let frames = env.create_database(&mut wtxn, Some("frames"))?;
        let traj_meta = env.create_database(&mut wtxn, Some("traj_meta"))?;
        let idx_natoms = env.create_database(&mut wtxn, Some("idx_natoms"))?;
        let idx_symbol = env.create_database(&mut wtxn, Some("idx_symbol"))?;
        let idx_energy = env.create_database(&mut wtxn, Some("idx_energy"))?;
        let idx_flags = env.create_database(&mut wtxn, Some("idx_flags"))?;
        let idx_elem_count = env.create_database(&mut wtxn, Some("idx_elem_count"))?;
        let idx_formula = env.create_database(&mut wtxn, Some("idx_formula"))?;
        let idx_fmax = env.create_database(&mut wtxn, Some("idx_fmax"))?;
        let idx_mass = env.create_database(&mut wtxn, Some("idx_mass"))?;
        let idx_volume = env.create_database(&mut wtxn, Some("idx_volume"))?;
        let idx_pbc = env.create_database(&mut wtxn, Some("idx_pbc"))?;
        let idx_meta = env.create_database(&mut wtxn, Some("idx_meta"))?;
        let frame_by_hash = env.create_database(&mut wtxn, Some("frame_by_hash"))?;
        let hash_by_frame = env.create_database(&mut wtxn, Some("hash_by_frame"))?;
        let frames_soa = env.create_database(&mut wtxn, Some("frames_soa"))?;
        let idx_topo = env.create_database(&mut wtxn, Some("idx_topo"))?;
        let topo_by_frame = env.create_database(&mut wtxn, Some("topo_by_frame"))?;
        let idx_canon = env.create_database(&mut wtxn, Some("idx_canon"))?;
        let canon_by_frame = env.create_database(&mut wtxn, Some("canon_by_frame"))?;
        let catalog_records = env.create_database(&mut wtxn, Some("catalog_records"))?;
        let work_claims = env.create_database(&mut wtxn, Some("work_claims"))?;
        wtxn.commit()?;

        Ok(Self {
            path,
            env,
            readonly: false,
            txn_gate: RwLock::new(()),
            frames,
            compress_frames: AtomicBool::new(true),
            traj_meta,
            idx_natoms,
            idx_symbol,
            idx_energy,
            idx_flags,
            idx_elem_count,
            idx_formula,
            idx_fmax,
            idx_mass,
            idx_volume,
            idx_pbc,
            idx_meta,
            frame_by_hash,
            hash_by_frame,
            frames_soa,
            idx_topo: Some(idx_topo),
            topo_by_frame: Some(topo_by_frame),
            idx_canon: Some(idx_canon),
            canon_by_frame: Some(canon_by_frame),
            catalog_records: Some(catalog_records),
            work_claims: Some(work_claims),
            clock: Arc::new(SystemClock),
        })
    }

    /// RCSO bytes for a unidirectional broadcast on the caller communicator
    /// (rank 0 of that comm packs, others unpack). Prefers a valid cooked
    /// blob; otherwise encodes from the CON text.
    pub fn pack_frame(&self, key: FrameKey) -> Result<Vec<u8>> {
        if let Some(b) = self.get_cooked_soa_bytes(key)? {
            if crate::cooked_soa::CookedSoa::try_decode(&b).is_some() {
                return Ok(b);
            }
        }
        let fr = self.get_frame(key)?;
        crate::cooked_soa::CookedSoa::encode_frame(&fr)
    }

    /// Many RCSO blobs in one RCSB envelope for a single Bcast on the caller comm.
    pub fn pack_frames(&self, keys: &[FrameKey]) -> Result<Vec<u8>> {
        let mut blobs = Vec::with_capacity(keys.len());
        for k in keys {
            blobs.push(self.pack_frame(*k)?);
        }
        crate::cooked_soa::encode_batch(&blobs)
    }

    /// Directory that holds this environment.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Wait until this process's LMDB env is gone. Required before
    /// `open_readonly` on the same path in the same process.
    pub fn close(self) {
        self.env.prepare_for_closing().wait();
    }

    /// Compact snapshot of `data.mdb` only. No lockfile. Creates `dest_dir`
    /// if needed; refuses if `dest_dir/data.mdb` already exists.
    pub fn snapshot_to(&self, dest_dir: impl AsRef<Path>) -> Result<()> {
        let dest = dest_dir.as_ref();
        fs::create_dir_all(dest)?;
        let data = dest.join("data.mdb");
        if data.exists() {
            return Err(Error::Message(format!(
                "snapshot dest exists: {}",
                data.display()
            )));
        }
        self.env.copy_to_file(&data, CompactionOption::Enabled)?;
        Ok(())
    }

    /// All frame keys in this env (for compaction / export pipelines).
    pub fn list_frame_keys(&self) -> Result<Vec<FrameKey>> {
        let rtxn = self.read_txn()?;
        let mut out = Vec::new();
        for item in self.frames.iter(&rtxn)? {
            let (k, _) = item?;
            if let Some(fk) = FrameKey::from_bytes(k) {
                out.push(fk);
            }
        }
        out.sort();
        Ok(out)
    }

    /// Copy one frame blob+indexes from this corpus into `dst` (same FrameKey).
    /// Used by join compaction; prepare keys outside dst exclusive section via append path on text.
    pub fn export_frame_blob(&self, key: FrameKey) -> Result<String> {
        self.get_frame_text(key)
    }

    /// When false, later ingests store raw UTF-8. Reads of either form are unchanged.
    pub fn set_compress_frames(&self, compress: bool) {
        self.compress_frames.store(compress, Ordering::Relaxed);
    }

    fn compress_on(&self) -> bool {
        self.compress_frames.load(Ordering::Relaxed)
    }

    /// CPU-only: derive every secondary key for one frame (call **outside** write_txn).
    /// Screening scalars come from [`readcon_core::index_proj::FrameIndexProjection`].
    /// The content hash is the UTF-8. Compression of that UTF-8 happens here, still
    /// outside the write transaction.
    fn build_index_puts(
        fk: FrameKey,
        frame: &ConFrame,
        text: String,
        compress: bool,
    ) -> Result<PreparedIndexPuts> {
        use readcon_core::index_proj::FrameIndexProjection;
        let hash = hash_frame_bytes(text.as_bytes()).to_bytes();
        let stored = crate::frame_codec::store_frame(&text, compress)?;
        let proj = FrameIndexProjection::from_frame(frame);
        let mut symbol_keys = Vec::new();
        let mut elem_count_keys = Vec::new();
        let mut seen = BTreeSet::new();
        for (sym, cnt) in &proj.species_counts {
            elem_count_keys.push(elem_count_key(sym, *cnt, fk));
            if seen.insert(sym.clone()) {
                symbol_keys.push(symbol_key(sym, fk));
            }
        }
        let formula_k = if proj.formula.is_empty() {
            None
        } else {
            Some(formula_key(&proj.formula, fk))
        };
        let mut flag_keys = Vec::new();
        let energy_k = proj.energy.and_then(|e| {
            flag_keys.push(flag_key(FLAG_HAS_ENERGY, fk));
            energy_bin_key(e, fk)
        });
        let fmax_k = if proj.has_forces {
            flag_keys.push(flag_key(FLAG_HAS_FORCES, fk));
            proj.fmax.and_then(|fm| fmax_bin_key(fm, fk))
        } else {
            None
        };
        if proj.has_velocities {
            flag_keys.push(flag_key(FLAG_HAS_VELOCITIES, fk));
        }
        let mass_k = proj.total_mass.and_then(|m| mass_bin_key(m, fk));
        let volume_k = proj.cell_volume.and_then(|v| volume_bin_key(v, fk));
        let pbc_k = proj
            .pbc
            .map(|p| pbc_key(crate::keys::pbc_mask_from_bools(p), fk));
        let mut meta_keys = Vec::new();
        for (ch, val) in [
            (META_TIME, proj.time),
            (META_TIMESTEP, proj.timestep),
            (META_FRAME_INDEX, proj.frame_index),
            (META_NEB_BEAD, proj.neb_bead),
            (META_NEB_BAND, proj.neb_band),
            (META_CHARGE, proj.charge),
            (META_MAGMOM, proj.magmom),
        ] {
            if let Some(x) = val {
                if let Some(k) = meta_scalar_key(ch, x, fk) {
                    meta_keys.push(k);
                }
            }
        }
        Ok(PreparedIndexPuts {
            fk,
            stored,
            hash,
            natoms_k: natoms_key(proj.n_atoms, fk),
            symbol_keys,
            elem_count_keys,
            formula_k,
            energy_k,
            fmax_k,
            mass_k,
            volume_k,
            pbc_k,
            flag_keys,
            meta_keys,
        })
    }

    /// Exclusive section: LMDB puts only (no hash/species/bin derivation).
    fn put_index_puts(&self, wtxn: &mut RwTxn, p: &PreparedIndexPuts) -> Result<()> {
        let fk_b = p.fk.to_bytes();
        self.frames.put(wtxn, &fk_b[..], &p.stored[..])?;
        self.hash_by_frame.put(wtxn, &fk_b[..], &p.hash[..])?;
        if self.frame_by_hash.get(wtxn, &p.hash[..])?.is_none() {
            self.frame_by_hash.put(wtxn, &p.hash[..], &fk_b[..])?;
        }
        self.idx_natoms.put(wtxn, &p.natoms_k[..], &())?;
        for sk in &p.symbol_keys {
            self.idx_symbol.put(wtxn, &sk[..], &())?;
        }
        for ek in &p.elem_count_keys {
            self.idx_elem_count.put(wtxn, &ek[..], &())?;
        }
        if let Some(ref fk_form) = p.formula_k {
            self.idx_formula.put(wtxn, &fk_form[..], &())?;
        }
        if let Some(ek) = p.energy_k {
            self.idx_energy.put(wtxn, &ek[..], &())?;
        }
        if let Some(fk_fm) = p.fmax_k {
            self.idx_fmax.put(wtxn, &fk_fm[..], &())?;
        }
        if let Some(k) = p.mass_k {
            self.idx_mass.put(wtxn, &k[..], &())?;
        }
        if let Some(k) = p.volume_k {
            self.idx_volume.put(wtxn, &k[..], &())?;
        }
        if let Some(pk) = p.pbc_k {
            self.idx_pbc.put(wtxn, &pk[..], &())?;
        }
        for fk_flag in &p.flag_keys {
            self.idx_flags.put(wtxn, &fk_flag[..], &())?;
        }
        for mk in &p.meta_keys {
            self.idx_meta.put(wtxn, &mk[..], &())?;
        }
        Ok(())
    }

    /// Drop one frame's index rows.
    ///
    /// Returns the content hash when `frame_by_hash` still names this frame.
    /// That posting is left in place so the caller can point it at another
    /// frame that stores the same bytes, or remove it when none does.
    fn delete_index_puts(
        &self,
        wtxn: &mut RwTxn,
        p: &PreparedIndexPuts,
    ) -> Result<Option<[u8; 16]>> {
        let fk_b = p.fk.to_bytes();
        let posted = match self.frame_by_hash.get(wtxn, &p.hash[..])? {
            Some(bytes) => FrameKey::from_bytes(bytes) == Some(p.fk),
            None => false,
        };
        let _ = self.frames.delete(wtxn, &fk_b[..])?;
        let _ = self.hash_by_frame.delete(wtxn, &fk_b[..])?;
        let _ = self.frames_soa.delete(wtxn, &fk_b[..])?;
        let _ = self.idx_natoms.delete(wtxn, &p.natoms_k[..])?;
        for sk in &p.symbol_keys {
            let _ = self.idx_symbol.delete(wtxn, &sk[..])?;
        }
        for ek in &p.elem_count_keys {
            let _ = self.idx_elem_count.delete(wtxn, &ek[..])?;
        }
        if let Some(ref fk_form) = p.formula_k {
            let _ = self.idx_formula.delete(wtxn, &fk_form[..])?;
        }
        if let Some(ek) = p.energy_k {
            let _ = self.idx_energy.delete(wtxn, &ek[..])?;
        }
        if let Some(fk_fm) = p.fmax_k {
            let _ = self.idx_fmax.delete(wtxn, &fk_fm[..])?;
        }
        if let Some(k) = p.mass_k {
            let _ = self.idx_mass.delete(wtxn, &k[..])?;
        }
        if let Some(k) = p.volume_k {
            let _ = self.idx_volume.delete(wtxn, &k[..])?;
        }
        if let Some(pk) = p.pbc_k {
            let _ = self.idx_pbc.delete(wtxn, &pk[..])?;
        }
        for fk_flag in &p.flag_keys {
            let _ = self.idx_flags.delete(wtxn, &fk_flag[..])?;
        }
        for mk in &p.meta_keys {
            let _ = self.idx_meta.delete(wtxn, &mk[..])?;
        }
        Ok(posted.then_some(p.hash))
    }

    /// `frame_by_hash` keeps one key per digest. After a frame is removed, a
    /// posting that named that frame moves to any frame that still stores the
    /// same bytes, or is deleted when the digest is gone.
    fn repoint_frame_by_hash(&self, wtxn: &mut RwTxn, stale: &[[u8; 16]]) -> Result<()> {
        if stale.is_empty() {
            return Ok(());
        }
        let mut survivor: BTreeMap<[u8; 16], FrameKey> = BTreeMap::new();
        {
            let mut iter = self.hash_by_frame.iter(wtxn)?;
            while let Some(Ok((key, hash))) = iter.next() {
                if hash.len() != 16 {
                    continue;
                }
                let mut digest = [0u8; 16];
                digest.copy_from_slice(hash);
                if survivor.contains_key(&digest) {
                    continue;
                }
                if let Some(fk) = FrameKey::from_bytes(key) {
                    survivor.insert(digest, fk);
                }
            }
        }
        for digest in stale {
            let posted = {
                let current = self.frame_by_hash.get(wtxn, &digest[..])?;
                current
                    .as_ref()
                    .and_then(|bytes| FrameKey::from_bytes(bytes))
            };
            let Some(posted) = posted else {
                continue;
            };
            let posted_bytes = posted.to_bytes();
            if self.hash_by_frame.get(wtxn, &posted_bytes[..])?.is_some() {
                continue;
            }
            match survivor.get(digest).copied() {
                Some(other) => {
                    let bytes = other.to_bytes();
                    self.frame_by_hash.put(wtxn, &digest[..], &bytes[..])?;
                }
                None => {
                    let _ = self.frame_by_hash.delete(wtxn, &digest[..])?;
                }
            }
        }
        Ok(())
    }

    /// Each frame of `text` with its source span. String and path ingest
    /// store and hash these spans, and [`Self::hash_con_text`] hashes them.
    fn raw_frame_spans(text: &str) -> impl Iterator<Item = Result<(ConFrame, &str)>> + '_ {
        let mut iter = ConFrameIterator::new(text);
        std::iter::from_fn(move || {
            iter.next_with_raw_span(text)
                .map(|item| item.map_err(|e| Error::Parse(e.to_string())))
        })
    }

    /// Parse path/string CON into owned blobs + frames (no exclusive LMDB write section).
    ///
    /// `start_idx` is the first `frame_idx`. Append starts at 0. Extend starts
    /// at the live frame count. Stored blobs are the raw spans.
    fn prepare_trajectory_str(
        traj_id: TrajId,
        file_contents: &str,
        start_idx: u32,
        compress: bool,
    ) -> Result<Vec<PreparedIndexPuts>> {
        let mut out = Vec::new();
        for (frame_idx, item) in (start_idx..).zip(Self::raw_frame_spans(file_contents)) {
            let (mut frame, blob) = item?;
            let decision = crate::units_canon::decide_ingested_frame_clock(
                &frame,
                None,
                crate::units_canon::FrameIngestOrigin::RawText,
            )?;
            let blob = if crate::units_canon::apply_ingested_clock_decision(&mut frame, &decision) {
                let mut buf = Cursor::new(Vec::new());
                {
                    let mut w = ConFrameWriter::with_float_format(&mut buf, FloatFormat::RoundTrip);
                    w.write_frame(&frame)
                        .map_err(|e| Error::Parse(format!("serialize: {e}")))?;
                }
                String::from_utf8(buf.into_inner())
                    .map_err(|e| Error::Message(format!("utf8: {e}")))?
            } else {
                blob.to_owned()
            };
            let fk = FrameKey { traj_id, frame_idx };
            out.push(Self::build_index_puts(fk, &frame, blob, compress)?);
        }
        Ok(out)
    }

    /// Serialize ConFrames to CON text **outside** write_txn (in-memory ingress path).
    ///
    /// These frames have no source text, so each finite value is written
    /// with [`FloatFormat::RoundTrip`] and parses back to the same binary64.
    fn prepare_trajectory_frames(
        traj_id: TrajId,
        frames: &[ConFrame],
        start_idx: u32,
        compress: bool,
    ) -> Result<Vec<PreparedIndexPuts>> {
        Self::prepare_trajectory_frames_formatted(
            traj_id,
            frames,
            start_idx,
            FloatFormat::RoundTrip,
            compress,
        )
    }

    fn prepare_trajectory_frames_formatted(
        traj_id: TrajId,
        frames: &[ConFrame],
        start_idx: u32,
        float_format: FloatFormat,
        compress: bool,
    ) -> Result<Vec<PreparedIndexPuts>> {
        let mut out = Vec::with_capacity(frames.len());
        for (frame_idx, fr) in (start_idx..).zip(frames.iter()) {
            let mut buf = Cursor::new(Vec::new());
            {
                let mut w = ConFrameWriter::with_float_format(&mut buf, float_format);
                w.write_frame(fr)
                    .map_err(|e| Error::Parse(format!("serialize: {e}")))?;
            }
            let blob = String::from_utf8(buf.into_inner())
                .map_err(|e| Error::Message(format!("utf8: {e}")))?;
            let fk = FrameKey { traj_id, frame_idx };
            out.push(Self::build_index_puts(fk, fr, blob, compress)?);
        }
        Ok(out)
    }

    /// Fail with `TrajExists` if `traj_id` already has metadata.
    ///
    /// The check runs in the caller's write transaction. A separate read
    /// transaction would let a second writer pass before either commit.
    #[cfg(any(feature = "mpi", test))]
    fn traj_claimed(txn: &RwTxn<'_>, corpus: &ConCorpus, traj_id: TrajId) -> Result<()> {
        let tid_key = traj_id.to_be_bytes();
        if let Some(existing) = corpus.traj_meta.get(txn, &tid_key[..])? {
            let meta: TrajMeta = serde_json::from_str(existing)?;
            return Err(Error::TrajExists(traj_id, meta.n_frames));
        }
        let mut it = corpus.frames.prefix_iter(txn, &tid_key[..])?;
        if it.next().transpose()?.is_some() {
            return Err(Error::Message(format!(
                "trajectory {traj_id} has frame records and no metadata; refusing to overwrite"
            )));
        }
        Ok(())
    }

    /// Derive one frame's index keys on any rank and encode them without the
    /// blob. Returns the 16-byte content hash and the encoded keys.
    #[cfg(feature = "mpi")]
    pub(crate) fn encode_frame_keys(
        fk: FrameKey,
        frame: &ConFrame,
        blob: &str,
    ) -> Result<([u8; 16], Vec<u8>, Vec<u8>)> {
        let p = Self::build_index_puts(fk, frame, blob.to_owned(), true)?;
        let mut v = Vec::with_capacity(160);
        fn put_u32(v: &mut Vec<u8>, b: &[u8]) -> Result<()> {
            let n = u32::try_from(b.len()).map_err(|_| {
                Error::Message(format!("encoded key length {} exceeds u32::MAX", b.len()))
            })?;
            v.extend_from_slice(&n.to_le_bytes());
            v.extend_from_slice(b);
            Ok(())
        }
        fn list<T: AsRef<[u8]>>(v: &mut Vec<u8>, xs: &[T]) -> Result<()> {
            let n = u32::try_from(xs.len()).map_err(|_| {
                Error::Message(format!(
                    "encoded key list length {} exceeds u32::MAX",
                    xs.len()
                ))
            })?;
            v.extend_from_slice(&n.to_le_bytes());
            for x in xs {
                put_u32(v, x.as_ref())?;
            }
            Ok(())
        }
        v.extend_from_slice(&p.hash);
        v.extend_from_slice(&p.natoms_k);
        list(&mut v, &p.symbol_keys)?;
        list(&mut v, &p.elem_count_keys)?;
        list(&mut v, p.formula_k.as_slice())?;
        list(&mut v, p.energy_k.as_slice())?;
        list(&mut v, p.fmax_k.as_slice())?;
        list(&mut v, p.mass_k.as_slice())?;
        list(&mut v, p.volume_k.as_slice())?;
        list(&mut v, p.pbc_k.as_slice())?;
        list(&mut v, &p.flag_keys)?;
        list(&mut v, &p.meta_keys)?;
        Ok((p.hash, v, p.stored))
    }

    /// Every table in LMDB key order as length-prefixed (name, key, value)
    /// records. LMDB page layout can differ between equal corpora; this dump
    /// cannot, so its digest is the determinism check for parallel ingest.
    pub fn canonical_dump(&self) -> Result<Vec<u8>> {
        let rtxn = self.read_txn()?;
        let mut out = Vec::new();
        let mut tables: Vec<(&str, Database<Bytes, Bytes>)> = vec![
            ("frames", self.frames.remap_types()),
            ("traj_meta", self.traj_meta.remap_types()),
            ("idx_natoms", self.idx_natoms.remap_types()),
            ("idx_symbol", self.idx_symbol.remap_types()),
            ("idx_energy", self.idx_energy.remap_types()),
            ("idx_flags", self.idx_flags.remap_types()),
            ("idx_elem_count", self.idx_elem_count.remap_types()),
            ("idx_formula", self.idx_formula.remap_types()),
            ("idx_fmax", self.idx_fmax.remap_types()),
            ("idx_mass", self.idx_mass.remap_types()),
            ("idx_volume", self.idx_volume.remap_types()),
            ("idx_pbc", self.idx_pbc.remap_types()),
            ("idx_meta", self.idx_meta.remap_types()),
            ("frame_by_hash", self.frame_by_hash),
            ("hash_by_frame", self.hash_by_frame),
            ("frames_soa", self.frames_soa),
        ];
        if let Some(d) = self.idx_topo {
            tables.push(("idx_topo", d.remap_types()));
        }
        if let Some(d) = self.topo_by_frame {
            tables.push(("topo_by_frame", d));
        }
        if let Some(d) = self.idx_canon {
            tables.push(("idx_canon", d.remap_types()));
        }
        if let Some(d) = self.canon_by_frame {
            tables.push(("canon_by_frame", d));
        }
        if let Some(d) = self.catalog_records {
            tables.push(("catalog_records", d));
        }
        if let Some(d) = self.work_claims {
            tables.push(("work_claims", d));
        }
        for (name, db) in tables {
            let name_bytes = name.as_bytes();
            out.extend_from_slice(&(name_bytes.len() as u64).to_le_bytes());
            out.extend_from_slice(name_bytes);
            for kv in db.iter(&rtxn)? {
                let (k, v) = kv?;
                for part in [k, v] {
                    out.extend_from_slice(&(part.len() as u64).to_le_bytes());
                    out.extend_from_slice(part);
                }
            }
        }
        Ok(out)
    }

    /// Share one zstd frame across an aligned run when that is shorter than
    /// the per-frame values. `prepared` must still be per-frame bytes from
    /// [`Self::build_index_puts`]. Runs outside the write transaction.
    fn group_prepared(prepared: &mut [PreparedIndexPuts]) -> Result<()> {
        if prepared.len() < 2 {
            return Ok(());
        }
        let texts: Vec<(u32, String)> = prepared
            .iter()
            .map(|p| Ok((p.fk.frame_idx, crate::frame_codec::load_frame(&p.stored)?)))
            .collect::<Result<_>>()?;
        let view: Vec<(u32, &str)> = texts.iter().map(|(i, s)| (*i, s.as_str())).collect();
        let packed = crate::frame_codec::pack_aligned(&view)?;
        for (p, stored) in prepared.iter_mut().zip(packed) {
            p.stored = stored;
        }
        Ok(())
    }

    /// Short exclusive commit: traj_meta guard + puts only (no parse / no ConFrameWriter).
    fn commit_prepared(
        &self,
        traj_id: TrajId,
        prepared: &mut [PreparedIndexPuts],
        source: String,
        replace_meta: bool,
        compress: bool,
    ) -> Result<u32> {
        if compress {
            Self::group_prepared(prepared)?;
        }
        let input_bytes = prepared_bytes(prepared).saturating_add(source.len());
        self.with_write(input_bytes, |wtxn| {
            let tid_key = traj_id.to_be_bytes();
            if !replace_meta {
                if let Some(existing) = self.traj_meta.get(wtxn, &tid_key[..])? {
                    let meta: TrajMeta = serde_json::from_str(existing)?;
                    return Err(Error::TrajExists(traj_id, meta.n_frames));
                }
            }
            for p in prepared.iter() {
                self.put_index_puts(wtxn, p)?;
            }
            let n_frames = prepared.last().map(|p| p.fk.frame_idx + 1).unwrap_or(0);
            let existing: Option<TrajMeta> = if replace_meta {
                self.traj_meta
                    .get(wtxn, &tid_key[..])?
                    .map(serde_json::from_str)
                    .transpose()?
            } else {
                None
            };
            let mut meta = existing.unwrap_or_default();
            meta.n_frames = n_frames;
            meta.source = source.clone();
            self.traj_meta
                .put(wtxn, &tid_key[..], &serde_json::to_string(&meta)?)?;
            Ok(n_frames)
        })
    }

    /// Ingest a UTF-8 CON file as a new trajectory. Gzip and zstd are not decompressed here.
    pub fn append_trajectory_path(&self, traj_id: TrajId, file: impl AsRef<Path>) -> Result<u32> {
        self.append_trajectory_path_units(traj_id, file, None)
    }

    /// Ingest a CON path and stamp canonical `units` into every frame's metadata.
    pub fn append_trajectory_path_units(
        &self,
        traj_id: TrajId,
        file: impl AsRef<Path>,
        units: Option<serde_json::Value>,
    ) -> Result<u32> {
        let text = fs::read_to_string(file.as_ref())?;
        let source = file.as_ref().display().to_string();
        let Some(units) = units else {
            return self.append_trajectory_str(traj_id, &text, source);
        };
        let units = crate::units_canon::canonicalize_units_object(units)?;
        let mut frames = Vec::new();
        for item in ConFrameIterator::new(&text) {
            let mut fr = item.map_err(|e| Error::Parse(e.to_string()))?;
            fr.header.set_units(units.clone());
            frames.push(fr);
        }
        self.append_trajectory_frames(traj_id, &frames, source)
    }

    /// Rewrite every frame of `traj_id` into `units`. Stored numbers are
    /// converted so the new label matches the values (not a silent relabel).
    pub fn set_trajectory_units(&self, traj_id: TrajId, units: serde_json::Value) -> Result<u32> {
        let keys = self.select(&Select::new().trajectory(traj_id))?;
        if keys.is_empty() {
            return Err(Error::Message("no frames for traj".into()));
        }
        let mut frames = Vec::with_capacity(keys.len());
        let mut old_puts = Vec::with_capacity(keys.len());
        for k in &keys {
            let blob = self.get_frame_text(*k)?;
            let mut fr = self.get_frame(*k)?;
            old_puts.push(Self::build_index_puts(*k, &fr, blob, self.compress_on())?);
            let merged = crate::units_canon::merge_units(fr.header.units(), units.clone())?;
            crate::units_canon::rescale_frame_units(&mut fr, &merged)?;
            fr.header.set_units(merged);
            frames.push(fr);
        }
        // Unit conversion retains the binary64 values of every stored field.
        let mut prepared = Self::prepare_trajectory_frames_formatted(
            traj_id,
            &frames,
            0,
            FloatFormat::RoundTrip,
            self.compress_on(),
        )?;
        if self.compress_on() {
            Self::group_prepared(&mut prepared)?;
        }
        let input_bytes = prepared_bytes(&prepared);
        self.with_write(input_bytes, |wtxn| {
            let mut stale_hashes = Vec::new();
            for p in &old_puts {
                if let Some(hash) = self.delete_index_puts(wtxn, p)? {
                    stale_hashes.push(hash);
                }
            }
            self.repoint_frame_by_hash(wtxn, &stale_hashes)?;
            for p in &prepared {
                self.put_index_puts(wtxn, p)?;
            }
            Ok(keys.len() as u32)
        })
    }

    /// Units object on one frame (after canonicalize on write).
    pub fn frame_units(&self, key: FrameKey) -> Result<Option<serde_json::Value>> {
        let fr = self.get_frame(key)?;
        Ok(fr.header.metadata.get("units").cloned())
    }

    /// Ingest CON text as a new trajectory. Returns the number of frames committed.
    pub fn append_trajectory_str(
        &self,
        traj_id: TrajId,
        file_contents: &str,
        source: impl Into<String>,
    ) -> Result<u32> {
        let source = source.into();
        // Prepare outside exclusive write section (parallel writers can parse concurrently).
        let mut prepared =
            Self::prepare_trajectory_str(traj_id, file_contents, 0, self.compress_on())?;
        self.commit_prepared(traj_id, &mut prepared, source, false, self.compress_on())
    }

    /// Append CON text onto an existing trajectory, or create it when it is absent.
    ///
    /// Stored blobs are the source spans, the same bytes
    /// [`Self::append_trajectory_str`] keeps. The content hash is the xxh3-128
    /// of that UTF-8. A later open that hashes the source file finds these
    /// frames on this trajectory.
    ///
    /// Callers that stream a long trajectory pass one chunk at a time so the
    /// prepared index rows for the whole file are not resident together.
    /// A chunk that does not parse is not written, and earlier frames stay.
    ///
    /// A store written by an older extend can hold frames at six decimal
    /// places. Opening that store does not rewrite those rows, and a later
    /// extend leaves them in place. Hashing the original spelling misses, so
    /// a resume of that file starts a new trajectory. Hashing the stored
    /// six-decimal spelling hits the same trajectory when the text still
    /// parses. A mass near `1e-9` can become `0.000000` at six decimals, and
    /// that text then fails mass validation.
    pub fn extend_trajectory_str(
        &self,
        traj_id: TrajId,
        file_contents: &str,
        source: impl Into<String>,
    ) -> Result<u32> {
        let (start_idx, prior) = self.read_extend_start(traj_id)?;
        let mut prepared =
            Self::prepare_trajectory_str(traj_id, file_contents, start_idx, self.compress_on())?;
        if self.compress_on() {
            Self::group_prepared(&mut prepared)?;
        }
        self.commit_extend(traj_id, &prepared, start_idx, prior, source.into())
    }

    /// Ingest already-parsed frames in one commit.
    ///
    /// Numbers are written with [`FloatFormat::RoundTrip`].
    /// Serialization happens before the write transaction. The Python
    /// binding does not call this with the whole trajectory: it commits
    /// groups of 64 frames so a long append does not hold every blob.
    pub fn append_trajectory_frames(
        &self,
        traj_id: TrajId,
        frames: &[ConFrame],
        source: impl Into<String>,
    ) -> Result<u32> {
        let source = source.into();
        let mut prepared = Self::prepare_trajectory_frames(traj_id, frames, 0, self.compress_on())?;
        self.commit_prepared(traj_id, &mut prepared, source, false, self.compress_on())
    }

    /// [`Self::append_trajectory_frames`] with an explicit number of decimal places.
    /// Use [`Self::append_trajectory_frames_with_float_format`] and
    /// [`FloatFormat::RoundTrip`] for exact binary64 observation storage.
    pub fn append_trajectory_frames_with_precision(
        &self,
        traj_id: TrajId,
        frames: &[ConFrame],
        source: impl Into<String>,
        precision: usize,
    ) -> Result<u32> {
        self.append_trajectory_frames_with_float_format(
            traj_id,
            frames,
            source,
            FloatFormat::DecimalPlaces(precision),
        )
    }

    /// Append frames using the selected CON numeric representation.
    pub fn append_trajectory_frames_with_float_format(
        &self,
        traj_id: TrajId,
        frames: &[ConFrame],
        source: impl Into<String>,
        float_format: FloatFormat,
    ) -> Result<u32> {
        let source = source.into();
        let mut prepared = Self::prepare_trajectory_frames_formatted(
            traj_id,
            frames,
            0,
            float_format,
            self.compress_on(),
        )?;
        self.commit_prepared(traj_id, &mut prepared, source, false, self.compress_on())
    }

    fn read_extend_start(&self, traj_id: TrajId) -> Result<(u32, Option<TrajMeta>)> {
        let rtxn = self.read_txn()?;
        let tid_key = traj_id.to_be_bytes();
        if let Some(existing) = self.traj_meta.get(&rtxn, &tid_key[..])? {
            let meta: TrajMeta = serde_json::from_str(existing)?;
            Ok((meta.n_frames, Some(meta)))
        } else {
            Ok((0, None))
        }
    }

    /// Same exclusive section as [`Self::extend_trajectory_frames`].
    /// Earlier frame keys are not rewritten.
    fn commit_extend(
        &self,
        traj_id: TrajId,
        prepared: &[PreparedIndexPuts],
        start_idx: u32,
        prior: Option<TrajMeta>,
        hint: String,
    ) -> Result<u32> {
        let input_bytes = prepared_bytes(prepared).saturating_add(hint.len());
        self.with_write(input_bytes, |wtxn| {
            let tid_key = traj_id.to_be_bytes();
            let live: Option<TrajMeta> =
                if let Some(existing) = self.traj_meta.get(wtxn, &tid_key[..])? {
                    Some(serde_json::from_str(existing)?)
                } else {
                    None
                };
            let live_n = live.as_ref().map(|m| m.n_frames).unwrap_or(0);
            if live_n != start_idx {
                return Err(Error::Message(format!(
                    "concurrent extend race on traj {traj_id}: expected start {start_idx}, live {live_n}"
                )));
            }
            for p in prepared {
                self.put_index_puts(wtxn, p)?;
            }
            let n_frames = prepared
                .last()
                .map(|p| p.fk.frame_idx + 1)
                .unwrap_or(start_idx);
            let mut meta = live.or_else(|| prior.clone()).unwrap_or_else(|| TrajMeta {
                source: hint.clone(),
                ..Default::default()
            });
            meta.n_frames = n_frames;
            self.traj_meta
                .put(wtxn, &tid_key[..], &serde_json::to_string(&meta)?)?;
            Ok(n_frames)
        })
    }

    /// Append frames to an existing trajectory (or create it). Returns new total frame count.
    /// Concurrent extend of the **same** `traj_id` is rejected if `n_frames` moved (TOCTOU guard).
    ///
    /// There is no source text to keep. Numbers are written with
    /// [`FloatFormat::RoundTrip`] so each finite value parses back to the same
    /// binary64.
    pub fn extend_trajectory_frames(
        &self,
        traj_id: TrajId,
        frames: &[ConFrame],
        source_hint: impl Into<String>,
    ) -> Result<u32> {
        self.extend_trajectory_frames_with_float_format(
            traj_id,
            frames,
            source_hint,
            FloatFormat::RoundTrip,
        )
    }

    /// [`Self::extend_trajectory_frames`] with the selected CON numeric
    /// representation.
    pub fn extend_trajectory_frames_with_float_format(
        &self,
        traj_id: TrajId,
        frames: &[ConFrame],
        source_hint: impl Into<String>,
        float_format: FloatFormat,
    ) -> Result<u32> {
        let (start_idx, prior) = self.read_extend_start(traj_id)?;
        let mut prepared = Self::prepare_trajectory_frames_formatted(
            traj_id,
            frames,
            start_idx,
            float_format,
            self.compress_on(),
        )?;
        if self.compress_on() {
            Self::group_prepared(&mut prepared)?;
        }
        self.commit_extend(traj_id, &prepared, start_idx, prior, source_hint.into())
    }

    /// [`Self::extend_trajectory_str`] from a CON path: create the
    /// trajectory or append the file's own frame text after the live count.
    pub fn extend_trajectory_path(&self, traj_id: TrajId, file: impl AsRef<Path>) -> Result<u32> {
        self.extend_trajectory_path_units(traj_id, file, None)
    }

    /// Append a CON path. Without `units`, the file text is stored as
    /// [`Self::extend_trajectory_str`] stores it. With `units`, each new frame
    /// is stamped and written with [`FloatFormat::RoundTrip`].
    pub fn extend_trajectory_path_units(
        &self,
        traj_id: TrajId,
        file: impl AsRef<Path>,
        units: Option<serde_json::Value>,
    ) -> Result<u32> {
        let text = fs::read_to_string(file.as_ref())?;
        let source = file.as_ref().display().to_string();
        let Some(units) = units else {
            return self.extend_trajectory_str(traj_id, &text, source);
        };
        let units = crate::units_canon::canonicalize_units_object(units)?;
        let mut frames = Vec::new();
        for item in ConFrameIterator::new(&text) {
            let mut fr = item.map_err(|e| Error::Parse(e.to_string()))?;
            fr.header.set_units(units.clone());
            frames.push(fr);
        }
        self.extend_trajectory_frames(traj_id, &frames, source)
    }

    fn clear_secondary(&self, wtxn: &mut RwTxn) -> Result<()> {
        self.idx_natoms.clear(wtxn)?;
        self.idx_symbol.clear(wtxn)?;
        self.idx_energy.clear(wtxn)?;
        self.idx_flags.clear(wtxn)?;
        self.idx_elem_count.clear(wtxn)?;
        self.idx_formula.clear(wtxn)?;
        self.idx_fmax.clear(wtxn)?;
        self.idx_mass.clear(wtxn)?;
        self.idx_volume.clear(wtxn)?;
        self.idx_pbc.clear(wtxn)?;
        self.idx_meta.clear(wtxn)?;
        self.frame_by_hash.clear(wtxn)?;
        self.hash_by_frame.clear(wtxn)?;
        Ok(())
    }

    /// Rebuild all secondary indexes from authoritative `frames` blobs (schema upgrade path).
    ///
    /// `idx_topo` is rebuilt from `topo_by_frame` only when every annotated
    /// trajectory records the same cutoff/graph/hops/method. Mixed parameters
    /// return an error without writing. Unannotated corpora leave `idx_topo`
    /// empty. The engine binary is not required for a matching rebuild.
    pub fn reindex(&self) -> Result<u32> {
        let recorded = self.collected_topo_params()?;
        self.with_write(0, |wtxn| {
            self.clear_secondary(wtxn)?;
            if let Some(idx) = self.idx_topo {
                idx.clear(wtxn)?;
            }

            let mut n = 0u32;
            // Collect keys first (heed iterator + puts on same txn is safer with snapshot list)
            let mut keys: Vec<Vec<u8>> = Vec::new();
            {
                let mut iter = self.frames.iter(wtxn)?;
                while let Some(Ok((k, _))) = iter.next() {
                    keys.push(k.to_vec());
                }
            }
            for k in keys {
                let Some(fk) = FrameKey::from_bytes(&k) else {
                    continue;
                };
                let Some(stored) = self.frames.get(wtxn, &k)? else {
                    continue;
                };
                let stored_owned = stored.to_vec();
                let blob_owned = crate::frame_codec::decode_frame(&stored_owned, &mut |idx| {
                    let hk = FrameKey {
                        traj_id: fk.traj_id,
                        frame_idx: idx,
                    }
                    .to_bytes();
                    match self.frames.get(&*wtxn, &hk[..])? {
                        Some(b) => Ok(b.to_vec()),
                        None => Err(Error::MissingFrame(FrameKey {
                            traj_id: fk.traj_id,
                            frame_idx: idx,
                        })),
                    }
                })?;
                let mut it = ConFrameIterator::new(&blob_owned);
                let frame = it
                    .next()
                    .ok_or_else(|| Error::Parse("empty blob on reindex".into()))?
                    .map_err(|e| Error::Parse(e.to_string()))?;
                // index_frame would put frames again — only indexes + hashes
                let hash = hash_frame_bytes(blob_owned.as_bytes());
                let hb = hash.to_bytes();
                let fk_b = fk.to_bytes();
                self.hash_by_frame.put(wtxn, &fk_b[..], &hb[..])?;
                if self.frame_by_hash.get(wtxn, &hb[..])?.is_none() {
                    self.frame_by_hash.put(wtxn, &hb[..], &fk_b[..])?;
                }
                let n_atoms = frame.atom_data.len() as u32;
                self.idx_natoms
                    .put(wtxn, &natoms_key(n_atoms, fk)[..], &())?;
                let counts = frame_species(&frame);
                for (sym, cnt) in &counts {
                    self.idx_elem_count
                        .put(wtxn, &elem_count_key(sym, *cnt, fk)[..], &())?;
                    self.idx_symbol.put(wtxn, &symbol_key(sym, fk)[..], &())?;
                }
                let formula = composition_formula(&counts);
                if !formula.is_empty() {
                    self.idx_formula
                        .put(wtxn, &formula_key(&formula, fk)[..], &())?;
                }
                if let Some(e) = frame_energy(&frame) {
                    if let Some(ek) = energy_bin_key(e, fk) {
                        self.idx_energy.put(wtxn, &ek[..], &())?;
                    }
                    self.idx_flags
                        .put(wtxn, &flag_key(FLAG_HAS_ENERGY, fk)[..], &())?;
                }
                if frame_has_forces(&frame) {
                    self.idx_flags
                        .put(wtxn, &flag_key(FLAG_HAS_FORCES, fk)[..], &())?;
                    if let Some(fm) = frame_fmax(&frame) {
                        if let Some(fk_fm) = fmax_bin_key(fm, fk) {
                            self.idx_fmax.put(wtxn, &fk_fm[..], &())?;
                        }
                    }
                }
                if frame_has_velocities(&frame) {
                    self.idx_flags
                        .put(wtxn, &flag_key(FLAG_HAS_VELOCITIES, fk)[..], &())?;
                }
                if let Some(m) = frame_total_mass(&frame) {
                    if let Some(k) = mass_bin_key(m, fk) {
                        self.idx_mass.put(wtxn, &k[..], &())?;
                    }
                }
                if let Some(v) = frame_cell_volume(&frame) {
                    if let Some(k) = volume_bin_key(v, fk) {
                        self.idx_volume.put(wtxn, &k[..], &())?;
                    }
                }
                if let Some(mask) = frame_pbc_mask(&frame) {
                    self.idx_pbc.put(wtxn, &pbc_key(mask, fk)[..], &())?;
                }
                let meta_puts: [(u8, Option<f64>); 7] = [
                    (META_TIME, frame_time(&frame)),
                    (META_TIMESTEP, frame_timestep(&frame)),
                    (META_FRAME_INDEX, frame_frame_index(&frame)),
                    (META_NEB_BEAD, frame_neb_bead(&frame)),
                    (META_NEB_BAND, frame_neb_band(&frame)),
                    (META_CHARGE, frame_charge(&frame)),
                    (META_MAGMOM, frame_magmom(&frame)),
                ];
                for (ch, val) in meta_puts {
                    if let Some(x) = val {
                        if let Some(k) = meta_scalar_key(ch, x, fk) {
                            self.idx_meta.put(wtxn, &k[..], &())?;
                        }
                    }
                }
                n += 1;
            }
            if recorded.is_some() {
                self.rebuild_idx_topo_from_stored(wtxn)?;
            }
            Ok(n)
        })
    }

    /// Replace the caller-defined metadata object of `traj_id`.
    ///
    /// `metadata` must be a JSON object. It describes the trajectory as a
    /// whole and is kept beside the frame count and source label, so frames
    /// appended later keep it. A missing trajectory is
    /// [`Error::MissingFrame`] for `(traj_id, 0)`.
    pub fn set_trajectory_metadata(
        &self,
        traj_id: TrajId,
        metadata: serde_json::Value,
    ) -> Result<()> {
        if !metadata.is_object() {
            return Err(Error::Message(
                "trajectory metadata must be a JSON object".into(),
            ));
        }
        let tid_key = traj_id.to_be_bytes();
        let size = metadata.to_string().len();
        self.with_write(size, |wtxn| {
            let mut meta: TrajMeta = match self.traj_meta.get(wtxn, &tid_key[..])? {
                Some(s) => serde_json::from_str(s)?,
                None => {
                    return Err(Error::MissingFrame(FrameKey {
                        traj_id,
                        frame_idx: 0,
                    }))
                }
            };
            meta.metadata = Some(metadata.clone());
            self.traj_meta
                .put(wtxn, &tid_key[..], &serde_json::to_string(&meta)?)?;
            Ok(())
        })
    }

    /// The caller-defined metadata object of `traj_id`: `None` when none was
    /// set, [`Error::MissingFrame`] for `(traj_id, 0)` when the trajectory
    /// does not exist.
    pub fn trajectory_metadata(&self, traj_id: TrajId) -> Result<Option<serde_json::Value>> {
        match self.traj_meta(traj_id)? {
            Some(meta) => Ok(meta.metadata),
            None => Err(Error::MissingFrame(FrameKey {
                traj_id,
                frame_idx: 0,
            })),
        }
    }

    /// Metadata for `traj_id`, or `None` when that trajectory has not been created.
    pub fn traj_meta(&self, traj_id: TrajId) -> Result<Option<TrajMeta>> {
        let rtxn = self.read_txn()?;
        let tid_key = traj_id.to_be_bytes();
        match self.traj_meta.get(&rtxn, &tid_key[..])? {
            None => Ok(None),
            Some(s) => Ok(Some(serde_json::from_str(s)?)),
        }
    }

    fn list_traj_metas(&self) -> Result<Vec<(TrajId, TrajMeta)>> {
        let rtxn = self.read_txn()?;
        let mut out = Vec::new();
        let mut iter = self.traj_meta.iter(&rtxn)?;
        while let Some(Ok((k, v))) = iter.next() {
            if k.len() != 8 {
                continue;
            }
            let mut tb = [0u8; 8];
            tb.copy_from_slice(k);
            out.push((u64::from_be_bytes(tb), serde_json::from_str(v)?));
        }
        Ok(out)
    }

    fn collected_topo_params(&self) -> Result<Option<TopologyParams>> {
        let mut seen: Option<TopologyParams> = None;
        for (_, meta) in self.list_traj_metas()? {
            if !meta.has_topo() {
                continue;
            }
            let rec = meta.topo_params();
            match &seen {
                None => seen = Some(rec),
                Some(prev) if prev.agrees(&rec) => {}
                Some(prev) => return Err(mixed_topo_error(prev, &rec)),
            }
        }
        Ok(seen)
    }

    fn require_topo_dbs(&self) -> Result<(Database<Bytes, Unit>, Database<Bytes, Bytes>)> {
        match (self.idx_topo, self.topo_by_frame) {
            (Some(idx), Some(by)) => Ok((idx, by)),
            _ => Err(Error::Message(
                "topology indexes missing; open the corpus for write to create idx_topo".into(),
            )),
        }
    }

    fn rebuild_idx_topo_from_stored(&self, wtxn: &mut RwTxn) -> Result<u32> {
        let (idx_topo, topo_by_frame) = self.require_topo_dbs()?;
        let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        {
            let mut iter = topo_by_frame.iter(wtxn)?;
            while let Some(Ok((k, v))) = iter.next() {
                pairs.push((k.to_vec(), v.to_vec()));
            }
        }
        let mut n = 0u32;
        for (fk_b, hex_b) in pairs {
            let Some(fk) = FrameKey::from_bytes(&fk_b) else {
                continue;
            };
            let hex = std::str::from_utf8(&hex_b)?;
            let hex = normalize_topo_hex(hex)?;
            idx_topo.put(wtxn, &topo_key(&hex, fk)[..], &())?;
            n += 1;
        }
        Ok(n)
    }

    fn put_topo_entry(
        &self,
        wtxn: &mut RwTxn,
        idx_topo: Database<Bytes, Unit>,
        topo_by_frame: Database<Bytes, Bytes>,
        fk: FrameKey,
        hex: &str,
    ) -> Result<()> {
        let fk_b = fk.to_bytes();
        if let Some(old) = topo_by_frame.get(wtxn, &fk_b[..])? {
            let old_hex = std::str::from_utf8(old)?;
            let _ = idx_topo.delete(wtxn, &topo_key(old_hex, fk)[..])?;
        }
        topo_by_frame.put(wtxn, &fk_b[..], hex.as_bytes())?;
        idx_topo.put(wtxn, &topo_key(hex, fk)[..], &())?;
        Ok(())
    }

    /// Stored topology HEX for one frame, if annotated.
    pub fn frame_topo_key(&self, key: FrameKey) -> Result<Option<String>> {
        let Some(by) = self.topo_by_frame else {
            return Ok(None);
        };
        let rtxn = self.read_txn()?;
        let fk_b = key.to_bytes();
        match by.get(&rtxn, &fk_b[..])? {
            None => Ok(None),
            Some(b) => Ok(Some(std::str::from_utf8(b)?.to_owned())),
        }
    }

    /// Populate `idx_topo` / `topo_by_frame` by shelling out to
    /// `seams fingerprint FILE --format json`.
    ///
    /// Cutoff is required. Default graph is `cutoff`, hops is 2. The binary
    /// comes from `opts.seams`, `SEAMS`, or `PATH`. A recorded method that
    /// disagrees with this run is refused so methods are never mixed.
    pub fn annotate_topology(&self, opts: AnnotateTopologyOpts) -> Result<u32> {
        let seams = resolve_seams_binary(opts.seams.as_deref())?;
        let (idx_topo, topo_by_frame) = self.require_topo_dbs()?;
        let recorded = self.collected_topo_params()?;
        if let Some(ref rec) = recorded {
            let cutoff_diff = rec.cutoff.is_some() && rec.cutoff != Some(opts.cutoff);
            let graph_diff = rec.graph.as_deref().is_some_and(|g| g != opts.graph);
            let hops_diff = rec.hops.is_some_and(|h| h != opts.hops);
            if cutoff_diff || graph_diff || hops_diff {
                let incoming = TopologyParams {
                    cutoff: Some(opts.cutoff),
                    graph: Some(opts.graph.clone()),
                    hops: Some(opts.hops),
                    method: rec.method.clone(),
                };
                return Err(mixed_topo_error(rec, &incoming));
            }
        }
        let metas = self.list_traj_metas()?;
        let mut pending: Vec<(FrameKey, String)> = Vec::new();
        let mut run_method: Option<String> = None;
        for (tid, meta) in &metas {
            if meta.n_frames == 0 {
                continue;
            }
            let mut blob = String::new();
            for frame_idx in 0..meta.n_frames {
                blob.push_str(&self.get_frame_text(FrameKey {
                    traj_id: *tid,
                    frame_idx,
                })?);
            }
            let recs = fingerprint_con_bytes(
                &seams,
                blob.as_bytes(),
                opts.cutoff,
                &opts.graph,
                opts.hops,
            )?;
            if recs.len() != meta.n_frames as usize {
                return Err(Error::Message(format!(
                    "seams fingerprint returned {} objects for traj {tid} with {} frames",
                    recs.len(),
                    meta.n_frames
                )));
            }
            for (i, rec) in recs.into_iter().enumerate() {
                match &run_method {
                    None => run_method = Some(rec.method.clone()),
                    Some(m) if m == &rec.method => {}
                    Some(m) => {
                        return Err(Error::Message(format!(
                            "seams fingerprint mixed methods in one run ({m} vs {})",
                            rec.method
                        )));
                    }
                }
                pending.push((
                    FrameKey {
                        traj_id: *tid,
                        frame_idx: i as u32,
                    },
                    rec.key,
                ));
            }
        }
        if let (Some(rec), Some(method)) = (recorded.as_ref(), run_method.as_deref()) {
            if rec.method.as_deref().is_some_and(|m| m != method) {
                let incoming = TopologyParams {
                    cutoff: Some(opts.cutoff),
                    graph: Some(opts.graph.clone()),
                    hops: Some(opts.hops),
                    method: Some(method.to_owned()),
                };
                return Err(mixed_topo_error(rec, &incoming));
            }
        }
        let Some(method) = run_method else {
            return Ok(0);
        };
        let input_bytes = pending
            .iter()
            .fold(0usize, |n, (_, hex)| n.saturating_add(hex.len()));
        self.with_write(input_bytes, |wtxn| {
            for (fk, hex) in &pending {
                self.put_topo_entry(wtxn, idx_topo, topo_by_frame, *fk, hex)?;
            }
            for (tid, meta) in &metas {
                let mut meta = meta.clone();
                meta.stamp_topo(opts.cutoff, &opts.graph, opts.hops, &method);
                let tid_key = tid.to_be_bytes();
                self.traj_meta
                    .put(wtxn, &tid_key[..], &serde_json::to_string(&meta)?)?;
            }
            Ok(pending.len() as u32)
        })
    }

    /// Fingerprint `file` with the recorded corpus parameters and look up
    /// `idx_topo`. Errors if nothing is annotated or if seams is missing.
    pub fn find_by_topology_path(&self, file: impl AsRef<Path>) -> Result<Vec<FrameKey>> {
        let rec = self.collected_topo_params()?.ok_or_else(|| {
            Error::Message(
                "no recorded topology parameters on this corpus; run annotate-topology first"
                    .into(),
            )
        })?;
        let cutoff = rec.cutoff_or_err()?;
        let graph = rec.graph_or_default();
        let hops = rec.hops_or_default();
        let seams = resolve_seams_binary(None)?;
        let recs = run_seams_fingerprint(&seams, file.as_ref(), cutoff, &graph, hops)?;
        self.lookup_topo_keys(recs.into_iter().map(|r| r.key))
    }

    /// Fingerprint CON text with the recorded corpus parameters.
    pub fn find_by_topology_text(&self, text: &str) -> Result<Vec<FrameKey>> {
        let rec = self.collected_topo_params()?.ok_or_else(|| {
            Error::Message(
                "no recorded topology parameters on this corpus; run annotate-topology first"
                    .into(),
            )
        })?;
        let cutoff = rec.cutoff_or_err()?;
        let graph = rec.graph_or_default();
        let hops = rec.hops_or_default();
        let seams = resolve_seams_binary(None)?;
        let recs = fingerprint_con_bytes(&seams, text.as_bytes(), cutoff, &graph, hops)?;
        self.lookup_topo_keys(recs.into_iter().map(|r| r.key))
    }

    fn lookup_topo_keys<I>(&self, hexes: I) -> Result<Vec<FrameKey>>
    where
        I: IntoIterator<Item = String>,
    {
        let mut out = BTreeSet::new();
        let Some(idx) = self.idx_topo else {
            return Ok(Vec::new());
        };
        let rtxn = self.read_txn()?;
        for hex in hexes {
            let pref = topo_prefix(&normalize_topo_hex(&hex)?);
            let mut iter = idx.prefix_iter(&rtxn, &pref)?;
            while let Some(Ok((k, _))) = iter.next() {
                if k.len() < 12 {
                    continue;
                }
                if let Some(fk) = FrameKey::from_bytes(&k[k.len() - 12..]) {
                    out.insert(fk);
                }
            }
        }
        Ok(out.into_iter().collect())
    }

    /// CON text of one stored frame. A grouped zstd blob is decoded for that frame only.
    pub fn get_frame_text(&self, key: FrameKey) -> Result<String> {
        let rtxn = self.read_txn()?;
        self.get_frame_text_txn(&rtxn, key)
    }

    fn stored_in(&self, rtxn: &heed::RoTxn<'_>, key: FrameKey) -> Result<Vec<u8>> {
        let fk_b = key.to_bytes();
        match self.frames.get(rtxn, &fk_b[..])? {
            Some(b) => Ok(b.to_vec()),
            None => Err(Error::MissingFrame(key)),
        }
    }

    fn get_frame_text_txn(&self, rtxn: &heed::RoTxn<'_>, key: FrameKey) -> Result<String> {
        let stored = self.stored_in(rtxn, key)?;
        crate::frame_codec::decode_frame(&stored, &mut |idx| {
            self.stored_in(
                rtxn,
                FrameKey {
                    traj_id: key.traj_id,
                    frame_idx: idx,
                },
            )
        })
    }

    /// Batch point-gets under **one** read transaction (extract / multi-reader hot path).
    pub fn get_frame_texts(&self, keys: &[FrameKey]) -> Result<Vec<String>> {
        let rtxn = self.read_txn()?;
        let mut out = Vec::with_capacity(keys.len());
        for &key in keys {
            out.push(self.get_frame_text_txn(&rtxn, key)?);
        }
        Ok(out)
    }

    /// Materialize every frame blob for `traj_id` in **one** read txn (full extract hot path).
    ///
    /// Copies each frame's CON text (decompressing a tagged value) into an owned
    /// `String` and folds those bytes so the campaign pays for the payload.
    /// Returns `(sum of lengths, byte checksum)` for observability.
    pub fn touch_trajectory_blobs(&self, traj_id: TrajId, n_frames: u32) -> Result<(u64, u64)> {
        let rtxn = self.read_txn()?;
        let mut total = 0u64;
        let mut checksum = 0u64;
        for frame_idx in 0..n_frames {
            let key = FrameKey { traj_id, frame_idx };
            // Owned copy — same cost class as get_frame_text, batched under one txn.
            let owned = self.get_frame_text_txn(&rtxn, key)?;
            total += owned.len() as u64;
            for (i, b) in owned.as_bytes().iter().enumerate() {
                checksum =
                    checksum.wrapping_add((*b as u64).wrapping_mul((i as u64).wrapping_add(1)));
            }
        }
        // Prevent dead-code elimination of the fold in optimized builds used by benchmarks.
        std::hint::black_box(checksum);
        Ok((total, checksum))
    }

    /// Parse one stored frame into a `readcon_core` `ConFrame`.
    pub fn get_frame(&self, key: FrameKey) -> Result<ConFrame> {
        let text = self.get_frame_text(key)?;
        let mut it = ConFrameIterator::new(&text);
        let fr = it
            .next()
            .ok_or_else(|| Error::Parse("empty blob".into()))?
            .map_err(|e| Error::Parse(e.to_string()))?;
        Ok(fr)
    }

    /// Raw optional cooked SoA bytes for `key` (None if never cooked).
    /// Does **not** read `frames` (CON text).
    pub fn get_cooked_soa_bytes(&self, key: FrameKey) -> Result<Option<Vec<u8>>> {
        let rtxn = self.read_txn()?;
        let fk_b = key.to_bytes();
        Ok(self.frames_soa.get(&rtxn, &fk_b[..])?.map(|b| b.to_vec()))
    }

    /// True if a **valid** RCSO blob is stored (decode succeeds). Missing/corrupt → false.
    /// Authority APIs must not use this flag to skip CON text.
    pub fn has_valid_cooked_soa(&self, key: FrameKey) -> Result<bool> {
        Ok(self.get_cooked_soa(key)?.is_some())
    }

    /// Decode cooked SoA if present and valid; `None` if missing or corrupt (CON text unchanged).
    /// Reads **only** `frames_soa`—no CON parse.
    pub fn get_cooked_soa(&self, key: FrameKey) -> Result<Option<crate::cooked_soa::CookedSoa>> {
        Ok(self
            .get_cooked_soa_bytes(key)?
            .and_then(|b| crate::cooked_soa::CookedSoa::try_decode(&b)))
    }

    /// Row-major `x, y, z` doubles for every atom of one frame (`3 * n`).
    ///
    /// A float64 row-major positions column is copied in one slice. Any
    /// other column is gathered with [`ConFrame::xyz_at`], the same values
    /// [`ConFrame::x_at`], [`ConFrame::y_at`], and [`ConFrame::z_at`] read.
    /// The cooked SoA blob is not consulted: this follows the parsed CON
    /// text, which stays the authority.
    pub fn positions_f64(&self, key: FrameKey) -> Result<Vec<f64>> {
        let frame = self.get_frame(key)?;
        Ok(positions_column_f64(&frame))
    }

    /// Positions, velocities, masses, atomic numbers, constraints, and the cell.
    ///
    /// A current RCSO blob is copied out of `frames_soa`. The CON text is
    /// parsed only when that blob is missing or does not carry the extended
    /// blocks. `frame` selects one frame; `None` reads the trajectory in
    /// index order.
    pub fn read_materialized(
        &self,
        traj_id: TrajId,
        frame: Option<u32>,
    ) -> Result<MaterializedRead> {
        self.read_materialized_span(traj_id, frame, None)
    }

    /// Frames with indexes `start..=end`, in index order, as one materialized read.
    ///
    /// `frame` is the single-frame read and ignores `span`.
    pub fn read_materialized_span(
        &self,
        traj_id: TrajId,
        frame: Option<u32>,
        span: Option<(u32, u32)>,
    ) -> Result<MaterializedRead> {
        let rtxn = self.read_txn()?;
        let keys = self.materialized_keys(&rtxn, traj_id, frame, span)?;
        let mut out = MaterializedRead::default();
        let mut n_atoms: Option<u32> = None;
        let mut forces_set = true;
        let mut velocities_set = true;
        for key in &keys {
            let fk_b = key.to_bytes();
            let cooked = self
                .frames_soa
                .get(&rtxn, &fk_b[..])?
                .and_then(crate::cooked_soa::MaterializedFrame::from_blob);
            let cooked = match cooked {
                Some(frame) => frame,
                None => {
                    let text = self.get_frame_text_txn(&rtxn, *key)?;
                    materialized_from_text(&text)?
                }
            };
            match n_atoms {
                None => n_atoms = Some(cooked.n_atoms),
                Some(prev) if prev == cooked.n_atoms => {}
                Some(prev) => {
                    return Err(Error::Message(format!(
                        "trajectory {traj_id} mixes {prev} and {} atoms",
                        cooked.n_atoms
                    )));
                }
            }
            if cooked.forces.is_empty() {
                if forces_set {
                    forces_set = false;
                    out.forces = Vec::new();
                }
            } else if forces_set {
                out.forces.extend_from_slice(&cooked.forces);
            }
            if !cooked.velocities_set {
                velocities_set = false;
            }
            out.positions.extend_from_slice(&cooked.positions);
            out.velocities.extend_from_slice(&cooked.velocities);
            out.masses.extend_from_slice(&cooked.masses);
            out.numbers.extend_from_slice(&cooked.numbers);
            out.constraints.extend_from_slice(&cooked.constraints);
            out.cells.extend_from_slice(&cooked.cell);
            out.energy.push(cooked.energy);
            out.energy_set.push(cooked.energy_set);
            out.frame_index.push(cooked.frame_index);
            out.frame_index_set.push(cooked.frame_index_set);
            out.pbc.extend_from_slice(&cooked.pbc);
            out.pbc_set.push(cooked.pbc_set);
            out.symbol_runs.push(cooked.symbol_runs);
        }
        out.n_frames = keys.len() as u32;
        out.n_atoms = n_atoms.unwrap_or(0);
        out.forces_set = forces_set && out.n_frames > 0;
        out.velocities_set = velocities_set && out.n_frames > 0;
        Ok(out)
    }

    fn materialized_keys(
        &self,
        rtxn: &heed::RoTxn<'_>,
        traj_id: TrajId,
        frame: Option<u32>,
        span: Option<(u32, u32)>,
    ) -> Result<Vec<FrameKey>> {
        if let Some(frame_idx) = frame {
            return Ok(vec![FrameKey { traj_id, frame_idx }]);
        }
        let prefix = traj_id.to_be_bytes();
        let mut keys = Vec::new();
        {
            let mut iter = self.frames.prefix_iter(rtxn, &prefix[..])?;
            for item in iter.by_ref() {
                let (k, _) = item?;
                let Some(fk) = FrameKey::from_bytes(k) else {
                    continue;
                };
                if fk.traj_id != traj_id {
                    continue;
                }
                if let Some((lo, hi)) = span {
                    if fk.frame_idx < lo || fk.frame_idx > hi {
                        continue;
                    }
                }
                keys.push(fk);
            }
        }
        keys.sort_unstable();
        Ok(keys)
    }

    /// Prefer valid cooked SoA (**no CON parse** on hit); otherwise parse CON text in `frames`.
    /// Exact CON bytes and JSON metadata stay in `frames`. Do not omit that tier.
    pub fn get_positions(&self, key: FrameKey) -> Result<Vec<[f64; 3]>> {
        // Fast path: frames_soa only.
        if let Some(c) = self.get_cooked_soa(key)? {
            return Ok(c.positions);
        }
        // Fallback: authoritative CON text → parse (never invent from indexes alone).
        let fr = self.get_frame(key)?;
        Ok((0..fr.atom_data.len()).map(|i| fr.xyz_at(i)).collect())
    }

    /// Prefer cooked forces when the RCSO flag block is present (**no CON parse** on hit);
    /// else parse CON (`None` if no forces on frame).
    pub fn get_forces(&self, key: FrameKey) -> Result<Option<Vec<[f64; 3]>>> {
        if let Some(c) = self.get_cooked_soa(key)? {
            if c.forces.is_some() {
                return Ok(c.forces);
            }
            // Cooked present but no forces block — fall through to CON for fidelity.
        }
        let fr = self.get_frame(key)?;
        if !fr.atom_data.iter().any(|a| a.force().is_some()) {
            return Ok(None);
        }
        Ok(Some(
            fr.atom_data
                .iter()
                .map(|a| a.force().unwrap_or([0.0; 3]))
                .collect(),
        ))
    }

    /// Prefer cooked velocities when present; else parse CON.
    pub fn get_velocities(&self, key: FrameKey) -> Result<Option<Vec<[f64; 3]>>> {
        if let Some(c) = self.get_cooked_soa(key)? {
            if c.velocities.is_some() {
                return Ok(c.velocities);
            }
        }
        let fr = self.get_frame(key)?;
        if !fr.atom_data.iter().any(|a| a.velocity().is_some()) {
            return Ok(None);
        }
        Ok(Some(
            fr.atom_data
                .iter()
                .map(|a| a.velocity().unwrap_or([0.0; 3]))
                .collect(),
        ))
    }

    /// Cook one frame from authoritative CON text (overwrite existing cooked entry).
    pub fn cook_frame(&self, key: FrameKey) -> Result<usize> {
        let fr = self.get_frame(key)?;
        let bytes = crate::cooked_soa::CookedSoa::encode_frame(&fr)?;
        let n = bytes.len();
        self.with_write(n, |wtxn| {
            let fk_b = key.to_bytes();
            self.frames_soa.put(wtxn, &fk_b[..], &bytes[..])?;
            Ok(n)
        })
    }

    /// On-disk `frames` value, tagged or legacy. Tests and `migrate` use this.
    fn stored_frame(&self, key: FrameKey) -> Result<Vec<u8>> {
        let rtxn = self.read_txn()?;
        let fk_b = key.to_bytes();
        match self.frames.get(&rtxn, &fk_b[..])? {
            Some(b) => Ok(b.to_vec()),
            None => Err(Error::MissingFrame(key)),
        }
    }

    /// Rewrite each trajectory's frame values to the current codec.
    ///
    /// Legacy UTF-8 and per-frame zstd become one shared zstd group when that
    /// group is shorter. A second call sees those bytes and writes nothing, so
    /// a group is not wrapped in another zstd frame. Hashes stay on the UTF-8.
    /// This does not cook `frames_soa`.
    pub fn migrate_frames(&self) -> Result<u32> {
        let keys = self.list_frame_keys()?;
        let mut trajs: Vec<TrajId> = keys.iter().map(|k| k.traj_id).collect();
        trajs.sort_unstable();
        trajs.dedup();
        let mut n = 0u32;
        for traj in trajs {
            n += self.repack_traj(traj)?;
        }
        Ok(n)
    }

    fn repack_traj(&self, traj_id: TrajId) -> Result<u32> {
        let keys: Vec<FrameKey> = self
            .list_frame_keys()?
            .into_iter()
            .filter(|k| k.traj_id == traj_id)
            .collect();
        if keys.is_empty() {
            return Ok(0);
        }
        let mut texts = Vec::with_capacity(keys.len());
        let mut old = Vec::with_capacity(keys.len());
        for key in &keys {
            texts.push((key.frame_idx, self.get_frame_text(*key)?));
            old.push(self.stored_frame(*key)?);
        }
        let view: Vec<(u32, &str)> = texts.iter().map(|(i, s)| (*i, s.as_str())).collect();
        let packed = crate::frame_codec::pack_aligned(&view)?;
        let changed: Vec<(FrameKey, Vec<u8>)> = keys
            .into_iter()
            .zip(packed)
            .enumerate()
            .filter_map(|(i, (key, next))| (next != old[i]).then_some((key, next)))
            .collect();
        let n = changed.len() as u32;
        if changed.is_empty() {
            return Ok(0);
        }
        let bytes = changed.iter().map(|(_, b)| b.len()).sum();
        self.with_write(bytes, |wtxn| {
            for (key, next) in &changed {
                let fk_b = key.to_bytes();
                self.frames.put(wtxn, &fk_b[..], next)?;
            }
            Ok(())
        })?;
        Ok(n)
    }

    /// Cook all frames that have CON text; returns number of frames cooked.
    /// Not called by ingest or [`Self::migrate_frames`].
    pub fn recook_all(&self) -> Result<u32> {
        let keys = self.list_frame_keys()?;
        let mut n = 0u32;
        for k in keys {
            self.cook_frame(k)?;
            n += 1;
        }
        Ok(n)
    }

    /// Drop cooked tier for one key (CON text and indexes untouched).
    pub fn delete_cooked_soa(&self, key: FrameKey) -> Result<()> {
        self.with_write(0, |wtxn| {
            let fk_b = key.to_bytes();
            let _ = self.frames_soa.delete(wtxn, &fk_b[..])?;
            Ok(())
        })
    }

    /// Ingest path with optional cook-on-write (still stores CON text as authority).
    pub fn append_trajectory_path_cook(
        &self,
        traj_id: TrajId,
        file: impl AsRef<Path>,
        cook: bool,
    ) -> Result<u32> {
        let n = self.append_trajectory_path(traj_id, file)?;
        if cook {
            for i in 0..n {
                self.cook_frame(FrameKey {
                    traj_id,
                    frame_idx: i,
                })?;
            }
        }
        Ok(n)
    }

    /// xxHash3-128 of the stored CON text, computed before compression.
    pub fn frame_hash(&self, key: FrameKey) -> Result<ContentHash> {
        let rtxn = self.read_txn()?;
        let fk_b = key.to_bytes();
        match self.hash_by_frame.get(&rtxn, &fk_b[..])? {
            Some(b) => ContentHash::from_bytes(b).ok_or_else(|| Error::Message("bad hash".into())),
            None => {
                let text = self.get_frame_text_txn(&rtxn, key)?;
                Ok(hash_frame_bytes(text.as_bytes()))
            }
        }
    }

    /// First frame stored under this content hash, if any.
    pub fn find_by_hash(&self, hash: ContentHash) -> Result<Option<FrameKey>> {
        let rtxn = self.read_txn()?;
        let hb = hash.to_bytes();
        match self.frame_by_hash.get(&rtxn, &hb[..])? {
            Some(b) => Ok(FrameKey::from_bytes(b)),
            None => Ok(None),
        }
    }

    /// xxHash3-128 of the first frame's source span in `text`.
    ///
    /// [`Self::append_trajectory_str`], [`Self::extend_trajectory_str`] and
    /// the path forms without units store that frame under this hash. The
    /// span is hashed as written, so every digit of the source spelling
    /// counts. Frames the corpus serialized itself (in-memory frames, a units
    /// stamp) are hashed from their stored text: see [`Self::frame_hash`].
    pub fn hash_con_text(text: &str) -> Result<ContentHash> {
        let (_, span) = Self::raw_frame_spans(text)
            .next()
            .ok_or_else(|| Error::Parse("no frame".into()))??;
        Ok(hash_frame_bytes(span.as_bytes()))
    }

    /// Canonical formula for a stored frame (decode once).
    pub fn frame_formula(&self, key: FrameKey) -> Result<String> {
        let fr = self.get_frame(key)?;
        Ok(composition_formula(&frame_species(&fr)))
    }

    /// Frames that match every predicate. The scan uses the secondary indexes.
    pub fn select(&self, sel: &Select) -> Result<Vec<FrameKey>> {
        let rtxn = self.read_txn()?;
        let mut sets: Vec<BTreeSet<FrameKey>> = Vec::new();

        if let Some(h) = sel.content_hash {
            let mut s = BTreeSet::new();
            if let Some(b) = self.frame_by_hash.get(&rtxn, &h[..])? {
                if let Some(fk) = FrameKey::from_bytes(b) {
                    if sel.traj_id.is_none_or(|t| t == fk.traj_id) {
                        s.insert(fk);
                    }
                }
            }
            sets.push(s);
        }

        if sel.natoms_min.is_some() || sel.natoms_max.is_some() {
            let lo = sel.natoms_min.unwrap_or(0);
            let hi = sel.natoms_max.unwrap_or(u32::MAX);
            let mut s = BTreeSet::new();
            let mut iter = self.idx_natoms.iter(&rtxn)?;
            while let Some(Ok((k, _))) = iter.next() {
                if k.len() < 16 {
                    continue;
                }
                let mut nb = [0u8; 4];
                nb.copy_from_slice(&k[..4]);
                let n = u32::from_be_bytes(nb);
                if n > hi {
                    break;
                }
                if n >= lo {
                    if let Some(fk) = FrameKey::from_bytes(&k[4..16]) {
                        if sel.traj_id.is_none_or(|t| t == fk.traj_id) {
                            s.insert(fk);
                        }
                    }
                }
            }
            sets.push(s);
        }

        for sym in &sel.symbols_all {
            let mut s = BTreeSet::new();
            let pref = symbol_prefix(sym);
            let mut iter = self.idx_symbol.prefix_iter(&rtxn, &pref)?;
            while let Some(Ok((k, _))) = iter.next() {
                if k.len() < 12 {
                    continue;
                }
                let fk_bytes = &k[k.len() - 12..];
                if let Some(fk) = FrameKey::from_bytes(fk_bytes) {
                    if sel.traj_id.is_none_or(|t| t == fk.traj_id) {
                        s.insert(fk);
                    }
                }
            }
            sets.push(s);
        }

        if let Some(ref formula) = sel.exact_formula {
            let mut s = BTreeSet::new();
            let pref = formula_prefix(formula);
            let mut iter = self.idx_formula.prefix_iter(&rtxn, &pref)?;
            while let Some(Ok((k, _))) = iter.next() {
                if k.len() < 12 {
                    continue;
                }
                let fk_bytes = &k[k.len() - 12..];
                if let Some(fk) = FrameKey::from_bytes(fk_bytes) {
                    if sel.traj_id.is_none_or(|t| t == fk.traj_id) {
                        s.insert(fk);
                    }
                }
            }
            sets.push(s);
        }

        if let Some(ref hex) = sel.topo_key {
            let mut s = BTreeSet::new();
            if let Some(idx) = self.idx_topo {
                let pref = topo_prefix(&normalize_topo_hex(hex)?);
                let mut iter = idx.prefix_iter(&rtxn, &pref)?;
                while let Some(Ok((k, _))) = iter.next() {
                    if k.len() < 12 {
                        continue;
                    }
                    let fk_bytes = &k[k.len() - 12..];
                    if let Some(fk) = FrameKey::from_bytes(fk_bytes) {
                        if sel.traj_id.is_none_or(|t| t == fk.traj_id) {
                            s.insert(fk);
                        }
                    }
                }
            }
            sets.push(s);
        }

        for (sym, exact_c) in &sel.element_count_exact {
            let mut s = BTreeSet::new();
            let pref = elem_count_symbol_prefix(sym);
            let mut iter = self.idx_elem_count.prefix_iter(&rtxn, &pref)?;
            while let Some(Ok((k, _))) = iter.next() {
                if let Some((c, fk)) = parse_elem_count_key(k, sym) {
                    if c == *exact_c && sel.traj_id.is_none_or(|t| t == fk.traj_id) {
                        s.insert(fk);
                    }
                }
            }
            sets.push(s);
        }

        for (sym, min_c) in &sel.element_count_min {
            let mut s = BTreeSet::new();
            let pref = elem_count_symbol_prefix(sym);
            let mut iter = self.idx_elem_count.prefix_iter(&rtxn, &pref)?;
            while let Some(Ok((k, _))) = iter.next() {
                if let Some((c, fk)) = parse_elem_count_key(k, sym) {
                    if c >= *min_c && sel.traj_id.is_none_or(|t| t == fk.traj_id) {
                        s.insert(fk);
                    }
                }
            }
            sets.push(s);
        }

        if sel.energy_min.is_some() || sel.energy_max.is_some() {
            let lo_e = sel.energy_min.unwrap_or(f64::NEG_INFINITY);
            let hi_e = sel.energy_max.unwrap_or(f64::INFINITY);
            let lo_bits = ordered_f64_bits(lo_e).unwrap_or(0);
            let hi_bits = ordered_f64_bits(hi_e).unwrap_or(u64::MAX);
            let mut s = BTreeSet::new();
            let mut iter = self.idx_energy.iter(&rtxn)?;
            while let Some(Ok((k, _))) = iter.next() {
                if k.len() < 20 {
                    continue;
                }
                let mut eb = [0u8; 8];
                eb.copy_from_slice(&k[..8]);
                let bits = u64::from_be_bytes(eb);
                if bits > hi_bits {
                    break;
                }
                if bits >= lo_bits {
                    if let Some(fk) = FrameKey::from_bytes(&k[8..20]) {
                        if sel.traj_id.is_none_or(|t| t == fk.traj_id) {
                            s.insert(fk);
                        }
                    }
                }
            }
            sets.push(s);
        }

        if sel.fmax_min.is_some() || sel.fmax_max.is_some() {
            let lo_e = sel.fmax_min.unwrap_or(0.0);
            let hi_e = sel.fmax_max.unwrap_or(f64::INFINITY);
            let lo_bits = ordered_f64_bits(lo_e).unwrap_or(0);
            let hi_bits = ordered_f64_bits(hi_e).unwrap_or(u64::MAX);
            let mut s = BTreeSet::new();
            let mut iter = self.idx_fmax.iter(&rtxn)?;
            while let Some(Ok((k, _))) = iter.next() {
                if k.len() < 20 {
                    continue;
                }
                let mut eb = [0u8; 8];
                eb.copy_from_slice(&k[..8]);
                let bits = u64::from_be_bytes(eb);
                if bits > hi_bits {
                    break;
                }
                if bits >= lo_bits {
                    if let Some(fk) = FrameKey::from_bytes(&k[8..20]) {
                        if sel.traj_id.is_none_or(|t| t == fk.traj_id) {
                            s.insert(fk);
                        }
                    }
                }
            }
            sets.push(s);
        }

        let scan_ord = |db: Database<Bytes, Unit>,
                        lo: Option<f64>,
                        hi: Option<f64>|
         -> Result<BTreeSet<FrameKey>> {
            let lo_e = lo.unwrap_or(f64::NEG_INFINITY);
            let hi_e = hi.unwrap_or(f64::INFINITY);
            let lo_bits = ordered_f64_bits(lo_e).unwrap_or(0);
            let hi_bits = ordered_f64_bits(hi_e).unwrap_or(u64::MAX);
            let mut s = BTreeSet::new();
            let mut iter = db.iter(&rtxn)?;
            while let Some(Ok((k, _))) = iter.next() {
                if k.len() < 20 {
                    continue;
                }
                let mut eb = [0u8; 8];
                eb.copy_from_slice(&k[..8]);
                let bits = u64::from_be_bytes(eb);
                if bits > hi_bits {
                    break;
                }
                if bits >= lo_bits {
                    if let Some(fk) = FrameKey::from_bytes(&k[8..20]) {
                        if sel.traj_id.is_none_or(|t| t == fk.traj_id) {
                            s.insert(fk);
                        }
                    }
                }
            }
            Ok(s)
        };

        if sel.mass_min.is_some() || sel.mass_max.is_some() {
            sets.push(scan_ord(self.idx_mass, sel.mass_min, sel.mass_max)?);
        }
        if sel.volume_min.is_some() || sel.volume_max.is_some() {
            sets.push(scan_ord(self.idx_volume, sel.volume_min, sel.volume_max)?);
        }

        if let Some(pbc) = sel.pbc_exact {
            let mask = pbc_mask_from_bools(pbc);
            let mut s = BTreeSet::new();
            let pref = [mask];
            let mut iter = self.idx_pbc.prefix_iter(&rtxn, &pref)?;
            while let Some(Ok((k, _))) = iter.next() {
                if k.len() < 13 {
                    continue;
                }
                if let Some(fk) = FrameKey::from_bytes(&k[1..13]) {
                    if sel.traj_id.is_none_or(|t| t == fk.traj_id) {
                        s.insert(fk);
                    }
                }
            }
            sets.push(s);
        }

        let scan_meta = |ch: u8, lo: Option<f64>, hi: Option<f64>| -> Result<BTreeSet<FrameKey>> {
            let lo_e = lo.unwrap_or(f64::NEG_INFINITY);
            let hi_e = hi.unwrap_or(f64::INFINITY);
            let lo_bits = ordered_f64_bits(lo_e).unwrap_or(0);
            let hi_bits = ordered_f64_bits(hi_e).unwrap_or(u64::MAX);
            let mut s = BTreeSet::new();
            let pref = [ch];
            let mut iter = self.idx_meta.prefix_iter(&rtxn, &pref)?;
            while let Some(Ok((k, _))) = iter.next() {
                if k.len() < 21 {
                    continue;
                }
                let mut eb = [0u8; 8];
                eb.copy_from_slice(&k[1..9]);
                let bits = u64::from_be_bytes(eb);
                if bits > hi_bits {
                    continue; // prefix iter not fully ordered across all, but within channel it is
                }
                if bits >= lo_bits {
                    if let Some(fk) = FrameKey::from_bytes(&k[9..21]) {
                        if sel.traj_id.is_none_or(|t| t == fk.traj_id) {
                            s.insert(fk);
                        }
                    }
                }
            }
            Ok(s)
        };

        if sel.time_min.is_some() || sel.time_max.is_some() {
            sets.push(scan_meta(META_TIME, sel.time_min, sel.time_max)?);
        }
        if sel.timestep_min.is_some() || sel.timestep_max.is_some() {
            sets.push(scan_meta(
                META_TIMESTEP,
                sel.timestep_min,
                sel.timestep_max,
            )?);
        }
        if sel.frame_index_min.is_some() || sel.frame_index_max.is_some() {
            sets.push(scan_meta(
                META_FRAME_INDEX,
                sel.frame_index_min,
                sel.frame_index_max,
            )?);
        }
        if sel.neb_bead_min.is_some() || sel.neb_bead_max.is_some() {
            sets.push(scan_meta(
                META_NEB_BEAD,
                sel.neb_bead_min,
                sel.neb_bead_max,
            )?);
        }
        if sel.neb_band_min.is_some() || sel.neb_band_max.is_some() {
            sets.push(scan_meta(
                META_NEB_BAND,
                sel.neb_band_min,
                sel.neb_band_max,
            )?);
        }
        if sel.charge_min.is_some() || sel.charge_max.is_some() {
            sets.push(scan_meta(META_CHARGE, sel.charge_min, sel.charge_max)?);
        }
        if sel.magmom_min.is_some() || sel.magmom_max.is_some() {
            sets.push(scan_meta(META_MAGMOM, sel.magmom_min, sel.magmom_max)?);
        }

        let mut push_flag = |flag: u8| -> Result<()> {
            let mut s = BTreeSet::new();
            let pref = [flag];
            let mut iter = self.idx_flags.prefix_iter(&rtxn, &pref)?;
            while let Some(Ok((k, _))) = iter.next() {
                if k.len() < 13 {
                    continue;
                }
                if let Some(fk) = FrameKey::from_bytes(&k[1..13]) {
                    if sel.traj_id.is_none_or(|t| t == fk.traj_id) {
                        s.insert(fk);
                    }
                }
            }
            sets.push(s);
            Ok(())
        };
        if sel.require_forces {
            push_flag(FLAG_HAS_FORCES)?;
        }
        if sel.require_velocities {
            push_flag(FLAG_HAS_VELOCITIES)?;
        }
        if sel.require_energy {
            push_flag(FLAG_HAS_ENERGY)?;
        }

        if sets.is_empty() {
            let mut s = BTreeSet::new();
            let mut iter = self.frames.iter(&rtxn)?;
            while let Some(Ok((k, _))) = iter.next() {
                if let Some(fk) = FrameKey::from_bytes(k) {
                    if sel.traj_id.is_none_or(|t| t == fk.traj_id) {
                        s.insert(fk);
                    }
                }
            }
            sets.push(s);
        } else if let Some(tid) = sel.traj_id {
            for set in &mut sets {
                set.retain(|fk| fk.traj_id == tid);
            }
        }

        // Intersect smallest-first to minimize temporary allocations.
        sets.sort_by_key(|s| s.len());
        let mut acc = sets.remove(0);
        for s in sets {
            if acc.is_empty() {
                break;
            }
            if s.len() < acc.len() {
                acc = s.intersection(&acc).copied().collect();
            } else {
                acc = acc.intersection(&s).copied().collect();
            }
        }

        let mut out: Vec<FrameKey> = acc.into_iter().collect();
        out.sort_unstable();
        if let Some(lim) = sel.limit {
            out.truncate(lim);
        }
        Ok(out)
    }

    /// Write the selected frames as extended XYZ. The destination must not exist.
    pub fn export_extxyz(
        &self,
        keys: &[FrameKey],
        path: impl AsRef<Path>,
        energy_key: &str,
    ) -> Result<usize> {
        use std::fs::OpenOptions;
        use std::io::BufWriter;
        let path = path.as_ref();
        if path.exists() {
            return Err(Error::Message(format!(
                "export_extxyz dest exists: {}",
                path.display()
            )));
        }
        let file = OpenOptions::new().write(true).create_new(true).open(path)?;
        let written = (|| -> Result<usize> {
            use std::io::Write;
            let mut w = BufWriter::new(file);
            let mut n = 0usize;
            for k in keys {
                let fr = self.get_frame(*k)?;
                write_frame_extxyz(&mut w, &fr, energy_key)?;
                n += 1;
            }
            w.flush()?;
            Ok(n)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(path);
        }
        written
    }

    /// Ingest every `.con` and `.convel` file in `dir`, numbered from `start_traj_id`.
    pub fn ingest_directory(
        &self,
        dir: impl AsRef<Path>,
        start_traj_id: TrajId,
    ) -> Result<Vec<(TrajId, u32, String)>> {
        self.ingest_directory_units(dir, start_traj_id, None)
    }

    /// Ingest every `.con`/`.convel` in `dir`, optionally stamping `units`.
    ///
    /// Files are sorted by path. Parse runs in chunks whose bounds depend
    /// only on the file count. Commits run in that same order.
    /// `RAYON_NUM_THREADS` sets the worker count (default: available parallelism).
    pub fn ingest_directory_units(
        &self,
        dir: impl AsRef<Path>,
        start_traj_id: TrajId,
        units: Option<serde_json::Value>,
    ) -> Result<Vec<(TrajId, u32, String)>> {
        self.ingest_directory_units_nthreads(dir, start_traj_id, units, ingest_thread_count())
    }

    /// [`Self::ingest_directory_units`] with an explicit worker count.
    pub fn ingest_directory_units_nthreads(
        &self,
        dir: impl AsRef<Path>,
        start_traj_id: TrajId,
        units: Option<serde_json::Value>,
        threads: usize,
    ) -> Result<Vec<(TrajId, u32, String)>> {
        let mut paths: Vec<_> = fs::read_dir(dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                name.ends_with(".con") || name.ends_with(".convel")
            })
            .collect();
        paths.sort();
        let n = paths.len();
        let bounds = ingest_chunk_bounds(n);
        let threads = threads.max(1);
        let compress = self.compress_on();
        let mut prepared: Vec<Result<Vec<PreparedIndexPuts>>> =
            (0..n).map(|_| Ok(Vec::new())).collect();
        if threads == 1 || bounds.len() <= 1 {
            for (lo, hi) in bounds {
                for i in lo..hi {
                    let tid = start_traj_id + i as u64;
                    prepared[i] = Self::prepare_path(tid, &paths[i], units.as_ref(), compress);
                }
            }
        } else {
            let next = AtomicUsize::new(0);
            let prepared_slots = std::sync::Mutex::new(prepared);
            std::thread::scope(|scope| {
                for _ in 0..threads.min(bounds.len()) {
                    let next = &next;
                    let bounds = &bounds;
                    let paths = &paths;
                    let units = &units;
                    let prepared_slots = &prepared_slots;
                    scope.spawn(move || loop {
                        let chunk = next.fetch_add(1, Ordering::Relaxed);
                        if chunk >= bounds.len() {
                            break;
                        }
                        let (lo, hi) = bounds[chunk];
                        for (i, path) in paths.iter().enumerate().take(hi).skip(lo) {
                            let tid = start_traj_id + i as u64;
                            let row = Self::prepare_path(tid, path, units.as_ref(), compress);
                            prepared_slots
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)[i] = row;
                        }
                    });
                }
            });
            prepared = prepared_slots
                .into_inner()
                .map_err(|_| Error::Message("parallel ingest mutex poisoned".into()))?;
        }
        let mut out = Vec::with_capacity(n);
        for (i, row) in prepared.into_iter().enumerate() {
            let mut puts = row?;
            let tid = start_traj_id + i as u64;
            let source = paths[i].display().to_string();
            let n_frames = self.commit_prepared(tid, &mut puts, source.clone(), false, compress)?;
            out.push((tid, n_frames, source));
        }
        Ok(out)
    }

    fn prepare_path(
        traj_id: TrajId,
        path: &Path,
        units: Option<&serde_json::Value>,
        compress: bool,
    ) -> Result<Vec<PreparedIndexPuts>> {
        let text = fs::read_to_string(path)?;
        let Some(units) = units else {
            return Self::prepare_trajectory_str(traj_id, &text, 0, compress);
        };
        let units = crate::units_canon::canonicalize_units_object(units.clone())?;
        let mut frames = Vec::new();
        for item in ConFrameIterator::new(&text) {
            let mut fr = item.map_err(|e| Error::Parse(e.to_string()))?;
            fr.header.set_units(units.clone());
            frames.push(fr);
        }
        Self::prepare_trajectory_frames(traj_id, &frames, 0, compress)
    }

    /// Sorted `database key value` lines for every logical entry.
    /// Values are hex so the dump does not depend on LMDB page layout.
    pub fn sorted_logical_dump(&self) -> Result<Vec<String>> {
        let rtxn = self.read_txn()?;
        let mut lines = Vec::new();
        fn hex(bytes: &[u8]) -> String {
            const DIGITS: &[u8] = b"0123456789abcdef";
            let mut s = String::with_capacity(bytes.len() * 2);
            for b in bytes {
                s.push(DIGITS[(b >> 4) as usize] as char);
                s.push(DIGITS[(b & 0xf) as usize] as char);
            }
            s
        }
        {
            let mut iter = self.frames.iter(&rtxn)?;
            while let Some(Ok((k, v))) = iter.next() {
                lines.push(format!("frames\t{}\t{}", hex(k), hex(v)));
            }
        }
        {
            let mut iter = self.traj_meta.iter(&rtxn)?;
            while let Some(Ok((k, v))) = iter.next() {
                lines.push(format!("traj_meta\t{}\t{}", hex(k), hex(v.as_bytes())));
            }
        }
        {
            let mut iter = self.frame_by_hash.iter(&rtxn)?;
            while let Some(Ok((k, v))) = iter.next() {
                lines.push(format!("frame_by_hash\t{}\t{}", hex(k), hex(v)));
            }
        }
        {
            let mut iter = self.hash_by_frame.iter(&rtxn)?;
            while let Some(Ok((k, v))) = iter.next() {
                lines.push(format!("hash_by_frame\t{}\t{}", hex(k), hex(v)));
            }
        }
        {
            let mut iter = self.frames_soa.iter(&rtxn)?;
            while let Some(Ok((k, v))) = iter.next() {
                lines.push(format!("frames_soa\t{}\t{}", hex(k), hex(v)));
            }
        }
        let unit_dbs: [(&str, Database<Bytes, Unit>); 11] = [
            ("idx_natoms", self.idx_natoms),
            ("idx_symbol", self.idx_symbol),
            ("idx_energy", self.idx_energy),
            ("idx_flags", self.idx_flags),
            ("idx_elem_count", self.idx_elem_count),
            ("idx_formula", self.idx_formula),
            ("idx_fmax", self.idx_fmax),
            ("idx_mass", self.idx_mass),
            ("idx_volume", self.idx_volume),
            ("idx_pbc", self.idx_pbc),
            ("idx_meta", self.idx_meta),
        ];
        for (name, db) in unit_dbs {
            let mut iter = db.iter(&rtxn)?;
            while let Some(Ok((k, ()))) = iter.next() {
                lines.push(format!("{name}\t{}", hex(k)));
            }
        }
        if let Some(db) = self.idx_topo {
            let mut iter = db.iter(&rtxn)?;
            while let Some(Ok((k, ()))) = iter.next() {
                lines.push(format!("idx_topo\t{}", hex(k)));
            }
        }
        if let Some(db) = self.topo_by_frame {
            let mut iter = db.iter(&rtxn)?;
            while let Some(Ok((k, v))) = iter.next() {
                lines.push(format!("topo_by_frame\t{}\t{}", hex(k), hex(v)));
            }
        }
        if let Some(db) = self.idx_canon {
            let mut iter = db.iter(&rtxn)?;
            while let Some(Ok((k, ()))) = iter.next() {
                lines.push(format!("idx_canon\t{}", hex(k)));
            }
        }
        if let Some(db) = self.canon_by_frame {
            let mut iter = db.iter(&rtxn)?;
            while let Some(Ok((k, v))) = iter.next() {
                lines.push(format!("canon_by_frame\t{}\t{}", hex(k), hex(v)));
            }
        }
        if let Some(db) = self.catalog_records {
            let mut iter = db.iter(&rtxn)?;
            while let Some(Ok((k, v))) = iter.next() {
                lines.push(format!("catalog_records\t{}\t{}", hex(k), hex(v)));
            }
        }
        if let Some(db) = self.work_claims {
            let mut iter = db.iter(&rtxn)?;
            while let Some(Ok((k, v))) = iter.next() {
                lines.push(format!("work_claims\t{}\t{}", hex(k), hex(v)));
            }
        }
        lines.sort();
        Ok(lines)
    }

    /// Build `idx_canon` / `canon_by_frame` for every stored frame.
    ///
    /// The content hash and `frame_by_hash` are not written. A duplicate
    /// `atom_id` aborts the rebuild and leaves the previous index in place.
    /// Run this again after a rewrite of the stored CON text.
    pub fn index_canonical_identity(&self) -> Result<u32> {
        let (idx, by) = self.require_canon_dbs()?;
        let keys = self.list_frame_keys()?;
        let mut rows = Vec::with_capacity(keys.len());
        for key in keys {
            let frame = self.get_frame(key)?;
            let ident = crate::canonical::canonical_identity(&frame)?;
            let content = self.frame_hash(key)?;
            rows.push((key, ident, content));
        }
        self.with_write(0, |wtxn| {
            idx.clear(wtxn)?;
            by.clear(wtxn)?;
            for (key, ident, content) in &rows {
                let fk_b = key.to_bytes();
                let value = crate::canonical::canon_record(
                    ident.version,
                    &ident.hash.to_bytes(),
                    &content.to_bytes(),
                );
                by.put(wtxn, &fk_b[..], &value[..])?;
                let ik =
                    crate::canonical::canon_index_key(ident.version, &ident.hash.to_bytes(), *key);
                idx.put(wtxn, &ik[..], &())?;
            }
            Ok(rows.len() as u32)
        })
    }

    /// Canonical identity of one stored frame, recomputed from its CON text.
    ///
    /// This does not read `idx_canon`. A duplicate `atom_id` is an error.
    pub fn frame_canonical_identity(
        &self,
        key: FrameKey,
    ) -> Result<crate::canonical::CanonicalIdentity> {
        let frame = self.get_frame(key)?;
        crate::canonical::canonical_identity(&frame)
    }

    /// Stored frames whose atoms match `frame` up to `atom_id` row order.
    ///
    /// `permutation[i]` is the index in `frame` of stored atom `i`. The
    /// corpus must already have been passed to [`Self::index_canonical_identity`].
    pub fn find_by_atom_order_frame(
        &self,
        frame: &ConFrame,
    ) -> Result<Vec<crate::canonical::AtomOrderHit>> {
        let mut hits = self.canonical_hits_for_frame(frame)?;
        for hit in &mut hits {
            hit.query_index = 0;
        }
        Ok(hits)
    }

    /// [`Self::find_by_atom_order_frame`] for every frame in `text`.
    pub fn find_by_atom_order_text(
        &self,
        text: &str,
    ) -> Result<Vec<crate::canonical::AtomOrderHit>> {
        let frames = crate::canonical::parse_con_frames(text)?;
        let mut hits = Vec::new();
        for (i, frame) in frames.iter().enumerate() {
            let mut part = self.canonical_hits_for_frame(frame)?;
            for hit in &mut part {
                hit.query_index = i as u32;
            }
            hits.extend(part);
        }
        Ok(hits)
    }

    /// [`Self::find_by_atom_order_text`] for a CON path.
    pub fn find_by_atom_order_path(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<Vec<crate::canonical::AtomOrderHit>> {
        let text = fs::read_to_string(path)?;
        self.find_by_atom_order_text(&text)
    }

    fn require_canon_dbs(&self) -> Result<(Database<Bytes, Unit>, Database<Bytes, Bytes>)> {
        match (self.idx_canon, self.canon_by_frame) {
            (Some(idx), Some(by)) => Ok((idx, by)),
            _ => Err(Error::Message(
                "canonical identity index is missing; open the corpus for write and run index-canonical"
                    .into(),
            )),
        }
    }

    fn canonical_hits_for_frame(
        &self,
        query: &ConFrame,
    ) -> Result<Vec<crate::canonical::AtomOrderHit>> {
        let ident = crate::canonical::canonical_identity(query)?;
        let candidates = self.canonical_candidates(&ident)?;
        let mut hits = Vec::with_capacity(candidates.len());
        for crate::canonical::IndexedIdentity {
            key,
            version,
            hash: canon_hash,
            content: recorded_content,
        } in candidates
        {
            if version != crate::canonical::CANONICAL_IDENTITY_VERSION {
                return Err(Error::Message(format!(
                    "canonical identity index version {version} is not {}; run index-canonical",
                    crate::canonical::CANONICAL_IDENTITY_VERSION
                )));
            }
            let live = self.frame_hash(key)?;
            if live.to_bytes() != recorded_content {
                return Err(Error::Message(format!(
                    "canonical identity index is stale for traj {} frame {}; run index-canonical",
                    key.traj_id, key.frame_idx
                )));
            }
            let stored = self.get_frame(key)?;
            let again = crate::canonical::canonical_identity(&stored)?;
            if again.version != ident.version || again.hash.to_bytes() != canon_hash {
                return Err(Error::Message(format!(
                    "canonical identity index does not match traj {} frame {}; run index-canonical",
                    key.traj_id, key.frame_idx
                )));
            }
            let permutation = crate::canonical::atom_order_permutation(&stored, query)?;
            hits.push(crate::canonical::AtomOrderHit {
                query_index: 0,
                key,
                permutation,
            });
        }
        hits.sort_by_key(|hit| hit.key);
        Ok(hits)
    }

    fn canonical_candidates(
        &self,
        ident: &crate::canonical::CanonicalIdentity,
    ) -> Result<Vec<crate::canonical::IndexedIdentity>> {
        let (idx, by) = self.require_canon_dbs()?;
        let rtxn = self.read_txn()?;
        let n_frames = count_entries(self.frames, &rtxn)?;
        let n_canon = count_entries(by, &rtxn)?;
        if n_frames == 0 {
            return Ok(Vec::new());
        }
        if n_canon == 0 {
            return Err(Error::Message(
                "canonical identity index is not built; run index-canonical".into(),
            ));
        }
        if n_canon != n_frames {
            return Err(Error::Message(format!(
                "canonical identity index is stale: {n_frames} frames, {n_canon} indexed; run index-canonical"
            )));
        }
        {
            for item in by.iter(&rtxn)? {
                let (k, v) = item?;
                let Some(fk) = FrameKey::from_bytes(k) else {
                    continue;
                };
                let Some((version, _, content)) = crate::canonical::parse_canon_record(v) else {
                    return Err(Error::Message(format!(
                        "canonical identity record for traj {} frame {} has the wrong length; run index-canonical",
                        fk.traj_id, fk.frame_idx
                    )));
                };
                if version != crate::canonical::CANONICAL_IDENTITY_VERSION {
                    return Err(Error::Message(format!(
                        "canonical identity index version {version} is not {}; run index-canonical",
                        crate::canonical::CANONICAL_IDENTITY_VERSION
                    )));
                }
                match self.hash_by_frame.get(&rtxn, k)? {
                    Some(live) if live == content => {}
                    _ => {
                        return Err(Error::Message(format!(
                            "canonical identity index is stale for traj {} frame {}; run index-canonical",
                            fk.traj_id, fk.frame_idx
                        )));
                    }
                }
            }
        }
        let hash = ident.hash.to_bytes();
        let prefix = crate::canonical::canon_index_prefix(ident.version, &hash);
        let mut keys = Vec::new();
        let mut iter = idx.prefix_iter(&rtxn, &prefix[..])?;
        while let Some(Ok((k, ()))) = iter.next() {
            if k.len() != 29 {
                continue;
            }
            let Some(fk) = FrameKey::from_bytes(&k[17..]) else {
                continue;
            };
            keys.push(fk);
        }
        drop(iter);
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            let fk_b = key.to_bytes();
            let Some(raw) = by.get(&rtxn, &fk_b[..])? else {
                return Err(Error::Message(format!(
                    "canonical identity index does not match traj {} frame {}; run index-canonical",
                    key.traj_id, key.frame_idx
                )));
            };
            let Some((version, canon_hash, content)) = crate::canonical::parse_canon_record(raw)
            else {
                return Err(Error::Message(format!(
                    "canonical identity record for traj {} frame {} has the wrong length; run index-canonical",
                    key.traj_id, key.frame_idx
                )));
            };
            out.push(crate::canonical::IndexedIdentity {
                key,
                version,
                hash: canon_hash,
                content,
            });
        }
        Ok(out)
    }

    /// Matching frames with duplicate content hashes removed. The first stored key wins.
    pub fn unique_frame_keys(&self, sel: &Select) -> Result<Vec<FrameKey>> {
        let keys = self.select(sel)?;
        let mut uniq = Vec::new();
        for k in keys {
            let h = self.frame_hash(k)?;
            if self.find_by_hash(h)? == Some(k) {
                uniq.push(k);
            }
        }
        Ok(uniq)
    }
}

/// One LMDB write transaction for an MPI ingest of this environment.
///
/// Frame records and trajectory metadata stay invisible until [`commit`](Self::commit).
/// Dropping the session, or crashing while it is open, aborts the transaction,
/// so a failed or partial ingest cannot leave frame records behind. The write
/// side of [`ConCorpus`]'s transaction lock is held for the whole session,
/// which is what stops a second writer from passing the existence check.
#[cfg(any(feature = "mpi", test))]
pub(crate) struct IngestSession<'a> {
    /// Declared first so the transaction aborts before the lock is released.
    txn: Option<RwTxn<'a>>,
    corpus: &'a ConCorpus,
    _guard: RwLockWriteGuard<'a, ()>,
}

#[cfg(any(feature = "mpi", test))]
impl<'a> IngestSession<'a> {
    pub(crate) fn begin(corpus: &'a ConCorpus) -> Result<Self> {
        let guard = corpus.write_guard();
        let txn = corpus.env.write_txn()?;
        Ok(Self {
            txn: Some(txn),
            corpus,
            _guard: guard,
        })
    }

    fn txn(&mut self) -> Result<&mut RwTxn<'a>> {
        self.txn
            .as_mut()
            .ok_or_else(|| Error::Message("ingest session is closed".into()))
    }

    /// Reserve `traj_id` for this transaction. Fails if metadata or any frame
    /// key for it is already stored.
    pub(crate) fn claim(&mut self, traj_id: TrajId) -> Result<()> {
        let corpus = self.corpus;
        let txn = self.txn()?;
        ConCorpus::traj_claimed(txn, corpus, traj_id)
    }

    fn put_prepared(&mut self, prepared: &[PreparedIndexPuts]) -> Result<()> {
        let corpus = self.corpus;
        let txn = self.txn()?;
        for p in prepared {
            corpus.put_index_puts(txn, p)?;
        }
        Ok(())
    }

    /// Stage trajectory metadata. Visible only after [`Self::commit`].
    pub(crate) fn put_traj_meta(
        &mut self,
        traj_id: TrajId,
        n_frames: u32,
        source: String,
    ) -> Result<()> {
        let meta = TrajMeta {
            n_frames,
            source,
            ..Default::default()
        };
        let text = serde_json::to_string(&meta)?;
        let corpus = self.corpus;
        let txn = self.txn()?;
        corpus
            .traj_meta
            .put(txn, &traj_id.to_be_bytes()[..], &text)?;
        Ok(())
    }

    /// Insert frames from encoded keys plus stored bytes, in slice order.
    /// Same puts as the serial path. Does not commit.
    #[cfg(feature = "mpi")]
    pub(crate) fn put_encoded(&mut self, rows: Vec<(FrameKey, Vec<u8>, Vec<u8>)>) -> Result<()> {
        struct Rd<'a>(&'a [u8]);
        impl<'a> Rd<'a> {
            fn take(&mut self, n: usize) -> Result<&'a [u8]> {
                if self.0.len() < n {
                    return Err(Error::Message("truncated MPI frame record".into()));
                }
                let (a, b) = self.0.split_at(n);
                self.0 = b;
                Ok(a)
            }
            fn take_array<const N: usize>(&mut self) -> Result<[u8; N]> {
                let (head, tail) = self
                    .0
                    .split_first_chunk::<N>()
                    .ok_or_else(|| Error::Message("truncated MPI frame record".into()))?;
                self.0 = tail;
                Ok(*head)
            }
            fn u32(&mut self) -> Result<usize> {
                Ok(u32::from_le_bytes(self.take_array::<4>()?) as usize)
            }
            fn list(&mut self) -> Result<Vec<Vec<u8>>> {
                let n = self.u32()?;
                (0..n)
                    .map(|_| {
                        let l = self.u32()?;
                        Ok(self.take(l)?.to_vec())
                    })
                    .collect()
            }
            fn fixed<const N: usize>(&mut self) -> Result<Vec<[u8; N]>> {
                self.list()?
                    .into_iter()
                    .map(|x| {
                        x.try_into()
                            .map_err(|_| Error::Message("bad MPI key width".into()))
                    })
                    .collect()
            }
        }
        let prepared = rows
            .into_iter()
            .map(|(fk, enc, stored)| {
                let mut r = Rd(&enc);
                let hash = r.take_array::<16>()?;
                let natoms_k = r.take_array::<16>()?;
                Ok(PreparedIndexPuts {
                    fk,
                    stored,
                    hash,
                    natoms_k,
                    symbol_keys: r.list()?,
                    elem_count_keys: r.list()?,
                    formula_k: r.list()?.pop(),
                    energy_k: r.fixed::<20>()?.pop(),
                    fmax_k: r.fixed::<20>()?.pop(),
                    mass_k: r.fixed::<20>()?.pop(),
                    volume_k: r.fixed::<20>()?.pop(),
                    pbc_k: r.fixed::<13>()?.pop(),
                    flag_keys: r.fixed::<13>()?,
                    meta_keys: r.fixed::<21>()?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        self.put_prepared(&prepared)
    }

    pub(crate) fn commit(mut self) -> Result<()> {
        let txn = self
            .txn
            .take()
            .ok_or_else(|| Error::Message("ingest session is closed".into()))?;
        txn.commit()?;
        Ok(())
    }
}

/// Leading mount roots that are write-once or lack POSIX mmap/flock coherence
/// for live LMDB environments (`data.mdb` + `lock.mdb`).
const DISALLOWED_REMOTE_ROOTS: &[&str] = &["dcache", "pnfs"];

/// Filesystem types reported in `/proc/self/mountinfo` that corrupt or refuse
/// live LMDB write environments.
const DISALLOWED_REMOTE_FSTYPES: &[&str] = &[
    "nfs",
    "nfs4",
    "davfs",
    "fuse.davfs",
    "fuse.rclone",
    "fuse.webdav",
    "fuse.s3fs",
    "fuse.gcsfuse",
    "cifs",
    "smb3",
    "dcache",
    "pnfs",
];

fn is_disallowed_remote_fstype(fstype: &str) -> bool {
    let lower = fstype.to_ascii_lowercase();
    DISALLOWED_REMOTE_FSTYPES.iter().any(|t| *t == lower)
}

fn unescape_mountinfo_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let d0 = bytes[i + 1];
            let d1 = bytes[i + 2];
            let d2 = bytes[i + 3];
            if (b'0'..=b'7').contains(&d0)
                && (b'0'..=b'7').contains(&d1)
                && (b'0'..=b'7').contains(&d2)
            {
                let val = ((d0 - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0');
                out.push(val);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Find the filesystem type of the longest-prefix mount containing `target`
/// from `/proc/self/mountinfo` contents.
fn mountinfo_fstype_for_path(mountinfo: &str, target: &Path) -> Option<(String, String)> {
    let mut best: Option<(usize, String, String)> = None;
    for line in mountinfo.lines() {
        let Some((pre, post)) = line.split_once(" - ") else {
            continue;
        };
        let mut pre_fields = pre.split_whitespace();
        let Some(mount_raw) = pre_fields.nth(4) else {
            continue;
        };
        let Some(fstype) = post.split_whitespace().next() else {
            continue;
        };
        let mount_str = unescape_mountinfo_field(mount_raw);
        let mount_path = Path::new(&mount_str);
        if target == mount_path || target.starts_with(mount_path) {
            let depth = mount_str.len();
            if best.as_ref().is_none_or(|(b, _, _)| depth > *b) {
                best = Some((depth, mount_str, fstype.to_string()));
            }
        }
    }
    best.map(|(_, mp, fs)| (mp, fs))
}

fn check_known_remote_prefix(path: &Path) -> Option<&'static str> {
    let mut comps = path.components();
    if !matches!(comps.next(), Some(std::path::Component::RootDir)) {
        return None;
    }
    if let Some(std::path::Component::Normal(first)) = comps.next() {
        if let Some(s) = first.to_str() {
            for &root in DISALLOWED_REMOTE_ROOTS {
                if s.eq_ignore_ascii_case(root) {
                    return Some(root);
                }
            }
        }
    }
    None
}

/// Refuse live writable LMDB environments on write-once or remote filesystems
/// such as dCache (`/dcache`), pNFS (`/pnfs`), NFS, or WebDAV FUSE mounts.
pub(crate) fn reject_remote_lmdb_path(path: &Path) -> Result<()> {
    if let Some(root) = check_known_remote_prefix(path) {
        return Err(Error::Message(format!(
            "refusing live LMDB ingest under /{root} ({}): dCache/pNFS and remote filesystems lack POSIX mmap/flock coherence; ingest on local storage, close writers, then drain/stage data.mdb",
            path.display()
        )));
    }
    #[cfg(target_os = "linux")]
    {
        let mut probe = Some(path);
        let mut resolved = None;
        while let Some(cur) = probe {
            if cur.exists() {
                if let Ok(canon) = fs::canonicalize(cur) {
                    resolved = Some(canon);
                    break;
                }
            }
            probe = cur.parent();
        }
        if let Some(canon) = resolved {
            if let Some(root) = check_known_remote_prefix(&canon) {
                return Err(Error::Message(format!(
                    "refusing live LMDB ingest under /{root} ({} -> {}): dCache/pNFS and remote filesystems lack POSIX mmap/flock coherence; ingest on local storage, close writers, then drain/stage data.mdb",
                    path.display(),
                    canon.display()
                )));
            }
            if let Ok(mountinfo) = fs::read_to_string("/proc/self/mountinfo") {
                if let Some((mp, fstype)) = mountinfo_fstype_for_path(&mountinfo, &canon) {
                    if is_disallowed_remote_fstype(&fstype) {
                        return Err(Error::Message(format!(
                            "refusing live LMDB ingest on remote filesystem type {fstype} mounted at {mp} ({}): LMDB requires local POSIX mmap/flock; ingest locally, close writers, then drain/stage data.mdb",
                            path.display()
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("resources/test")
            .join(name)
    }

    fn fixtures_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/test")
    }

    #[test]
    fn parse_map_size_suffixes() {
        assert_eq!(parse_map_size("1048576"), Some(1 << 20));
        assert_eq!(parse_map_size("512M"), Some(512 << 20));
        assert_eq!(parse_map_size(" 8g "), Some(8usize << 30));
        assert_eq!(parse_map_size("2T"), Some(2usize << 40));
        assert_eq!(parse_map_size("0"), None);
        assert_eq!(parse_map_size("big"), None);
        assert_eq!(parse_map_size(""), None);
    }

    #[test]
    fn map_size_env_overrides_default_and_request_overrides_env() {
        let dir = tempfile::tempdir().unwrap();
        // Larger than the default, so concurrent tests that open corpora are unaffected.
        std::env::set_var(MAP_SIZE_ENV, "3G");
        let from_env = initial_map_size(dir.path(), None).unwrap();
        let requested = initial_map_size(dir.path(), Some(5 << 20)).unwrap();
        std::env::remove_var(MAP_SIZE_ENV);
        assert_eq!(from_env, 3usize << 30);
        assert_eq!(requested, 5 << 20);
        assert_eq!(
            initial_map_size(dir.path(), None).unwrap(),
            DEFAULT_MAP_SIZE
        );
    }

    #[test]
    fn small_map_fills_then_reserve_map_grows_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open_with_map_size(dir.path(), 1 << 20).unwrap();
        assert_eq!(db.map_size(), 1 << 20);
        let grown = db.reserve_map(3 << 20).unwrap();
        assert!(grown >= 3 << 20, "{grown}");
        assert!(grown >= db.map_size());
    }

    /// A 1 MiB map ingests 4 MiB through `append_trajectory_path` with no
    /// `reserve_map`. The write hits `MDB_MAP_FULL`, grows, and retries.
    #[test]
    fn serial_path_grows_1mib_map_for_4mib_input() {
        let one = std::fs::read_to_string(fixture("sulfolene.con")).unwrap();
        let text = one.repeat((4 << 20) / one.len() + 1);
        assert!(text.len() >= 4 << 20, "{}", text.len());
        let src = tempfile::tempdir().unwrap();
        let file = src.path().join("big.con");
        std::fs::write(&file, &text).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open_with_map_size(dir.path(), 1 << 20).unwrap();
        assert_eq!(db.map_size(), 1 << 20);
        let n = db.append_trajectory_path(1, &file).unwrap();
        assert!(n > 1, "{n}");
        assert!(db.map_size() > 1 << 20, "{}", db.map_size());
        drop(db);
        let used = std::fs::metadata(dir.path().join("data.mdb"))
            .unwrap()
            .len() as usize;
        let db = ConCorpus::open_with_map_size(dir.path(), 1 << 20).unwrap();
        assert!(db.map_size() >= 2 * used, "{} vs {used}", db.map_size());
        assert_eq!(db.traj_meta(1).unwrap().unwrap().n_frames, n);
    }

    #[test]
    fn ingest_dump_identical_at_1_2_3_8_threads() {
        let src = tempfile::tempdir().unwrap();
        for name in ["a.con", "b.convel", "c.con", "d.con"] {
            let from = if name.ends_with(".convel") {
                fixture("tiny_cuh2.convel")
            } else if name.starts_with('c') {
                fixture("tiny_cuh2_forces.con")
            } else if name.starts_with('d') {
                fixture("tiny_multi_cuh2.con")
            } else {
                fixture("tiny_cuh2.con")
            };
            std::fs::copy(from, src.path().join(name)).unwrap();
        }
        let mut dumps = Vec::new();
        for threads in [1usize, 2, 3, 8] {
            let dir = tempfile::tempdir().unwrap();
            let db = ConCorpus::open(dir.path()).unwrap();
            let rows = db
                .ingest_directory_units_nthreads(src.path(), 1, None, threads)
                .unwrap();
            assert_eq!(rows.len(), 4);
            let ids: Vec<u64> = rows.iter().map(|r| r.0).collect();
            assert_eq!(ids, vec![1, 2, 3, 4]);
            let dump = db.sorted_logical_dump().unwrap();
            assert!(dump.iter().any(|l| l.starts_with("frames\t")));
            assert!(dump.iter().any(|l| l.starts_with("traj_meta\t")));
            dumps.push(dump);
        }
        for dump in &dumps[1..] {
            assert_eq!(dump, &dumps[0]);
        }
    }

    #[test]
    fn ingest_first_error_independent_of_thread_count() {
        let src = tempfile::tempdir().unwrap();
        std::fs::copy(fixture("tiny_cuh2.con"), src.path().join("a.con")).unwrap();
        std::fs::write(src.path().join("b.con"), "not a con frame\n").unwrap();
        std::fs::write(src.path().join("c.con"), "also not a frame\n").unwrap();
        let mut messages = Vec::new();
        for threads in [1usize, 2, 3, 8] {
            let dir = tempfile::tempdir().unwrap();
            let db = ConCorpus::open(dir.path()).unwrap();
            let err = db
                .ingest_directory_units_nthreads(src.path(), 1, None, threads)
                .unwrap_err();
            messages.push(err.to_string());
        }
        for msg in &messages[1..] {
            assert_eq!(msg, &messages[0], "{messages:?}");
        }
        assert!(!messages[0].is_empty(), "{messages:?}");
        let lower = messages[0].to_lowercase();
        assert!(
            lower.contains("parse")
                || lower.contains("invalid")
                || lower.contains("incomplete")
                || lower.contains("header"),
            "{messages:?}"
        );
    }

    #[test]
    fn ingest_chunk_bounds_depend_on_file_count_only() {
        assert!(ingest_chunk_bounds(0).is_empty());
        assert_eq!(
            ingest_chunk_bounds(8),
            (0..8).map(|i| (i, i + 1)).collect::<Vec<_>>()
        );
        let sixteen = ingest_chunk_bounds(16);
        assert_eq!(sixteen.len(), 8);
        assert_eq!(sixteen[0], (0, 2));
        assert_eq!(sixteen[7], (14, 16));
        assert_eq!(ingest_chunk_bounds(10), ingest_chunk_bounds(10));
    }

    #[test]
    fn ingest_hash_dedup_and_select() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let n = db
            .append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        assert!(n >= 1);
        let k0 = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        let h = db.frame_hash(k0).unwrap();
        assert_eq!(db.find_by_hash(h).unwrap(), Some(k0));

        let by_hash = db.select(&Select::new().exact_hash(h.to_bytes())).unwrap();
        assert_eq!(by_hash, vec![k0]);

        let cu = db
            .select(&Select::new().require_symbol("Cu").trajectory(1))
            .unwrap();
        assert!(!cu.is_empty());

        let n2 = db
            .append_trajectory_path(2, fixture("tiny_multi_cuh2.con"))
            .unwrap();
        assert!(n2 >= 2);
    }

    #[test]
    fn get_velocities_returns_native_convel() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("tiny_cuh2.convel"))
            .unwrap();
        let v = db
            .get_velocities(FrameKey {
                traj_id: 1,
                frame_idx: 0,
            })
            .unwrap()
            .expect("velocities");
        assert!((v[0][0] - 0.001234).abs() < 1e-12, "got {}", v[0][0]);
        assert!(db
            .get_velocities(FrameKey {
                traj_id: 1,
                frame_idx: 0,
            })
            .unwrap()
            .is_some());
        db.append_trajectory_path(2, fixture("tiny_cuh2.con"))
            .unwrap();
        assert!(db
            .get_velocities(FrameKey {
                traj_id: 2,
                frame_idx: 0,
            })
            .unwrap()
            .is_none());
    }

    #[test]
    fn caller_units_canonical_in_con_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path_units(
            1,
            fixture("tiny_cuh2.con"),
            Some(serde_json::json!({
                "length": "A",
                "energy": "ev",
                "time": "femtosecond"
            })),
        )
        .unwrap();
        let k = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        let u = db.frame_units(k).unwrap().expect("units");
        assert_eq!(u["length"], "angstrom");
        assert_eq!(u["energy"], "eV");
        assert_eq!(u["time"], "fs");
        let text = db.get_frame_text(k).unwrap();
        assert!(text.contains("angstrom"), "{text}");
        assert!(text.contains("fs"), "{text}");
        db.set_trajectory_units(
            1,
            serde_json::json!({"length": "nm", "energy": "hartree", "time": "ps"}),
        )
        .unwrap();
        let u2 = db.frame_units(k).unwrap().expect("units");
        assert_eq!(u2["length"], "nm");
        assert_eq!(u2["energy"], "hartree");
        assert_eq!(u2["time"], "ps");
        let fr0 = db.get_frame(k).unwrap();
        let vol_nm = crate::frame_scalars::frame_cell_volume(&fr0).expect("vol");
        let old_ang_vol = vol_nm * 1000.0;
        let stale = db
            .select(&Select::new().volume_range(old_ang_vol * 0.5, old_ang_vol * 1.5))
            .unwrap();
        assert!(
            stale.is_empty(),
            "old angstrom volume key must be gone after set_units"
        );
        let fresh = db
            .select(&Select::new().volume_range(vol_nm * 0.5, vol_nm * 1.5))
            .unwrap();
        assert_eq!(fresh, vec![k]);
    }

    #[test]
    fn ingest_keeps_electronvolt_prefix_and_natural_time() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        for (traj_id, energy) in [(1, "MeV"), (2, "meV")] {
            db.append_trajectory_path_units(
                traj_id,
                fixture("tiny_cuh2.con"),
                Some(serde_json::json!({
                    "length": "angstrom",
                    "energy": energy,
                    "time": crate::NATURAL_TIME_UNIT
                })),
            )
            .unwrap();
            let key = FrameKey {
                traj_id,
                frame_idx: 0,
            };
            let units = db.frame_units(key).unwrap().unwrap();
            assert_eq!(units["energy"], energy);
            // Below major 4 the stored label stays ASCII.
            assert_eq!(units["time"], crate::NATURAL_TIME_UNIT);
        }
    }

    /// Existing corpora hold `amu` for a caller's `u`, `Da` or `dalton`.
    #[test]
    fn stored_amu_label_equals_dalton_label_in_value() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let text = fs::read_to_string(fixture("tiny_cuh2.con")).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        lines[1] =
            r#"{"con_spec_version":3,"units":{"length":"angstrom","energy":"eV","mass":"amu"}}"#;
        let old_text = lines.join("\n") + "\n";
        db.append_trajectory_str(1, &old_text, "old").unwrap();
        let path = dir.path().join("old.con");
        fs::write(&path, &old_text).unwrap();
        db.append_trajectory_path_units(
            2,
            &path,
            Some(serde_json::json!({"length": "angstrom", "energy": "eV", "mass": "u"})),
        )
        .unwrap();
        let frame = |traj_id| {
            db.get_frame(FrameKey {
                traj_id,
                frame_idx: 0,
            })
            .unwrap()
        };
        let (old, new) = (frame(1), frame(2));
        assert_eq!(old.header.mass_unit(), "amu");
        assert_eq!(new.header.mass_unit(), "u");
        assert_eq!(new.header.masses_per_type, old.header.masses_per_type);

        db.set_trajectory_units(1, serde_json::json!({"mass": "u"}))
            .unwrap();
        let relabelled = frame(1);
        assert_eq!(relabelled.header.mass_unit(), "u");
        assert_eq!(
            relabelled.header.masses_per_type,
            old.header.masses_per_type
        );
    }

    #[test]
    fn hash_index_follows_surviving_duplicate_after_unit_change() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let path = fixture("tiny_cuh2.con");
        db.append_trajectory_path(1, &path).unwrap();
        db.append_trajectory_path(2, &path).unwrap();
        let k1 = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        let k2 = FrameKey {
            traj_id: 2,
            frame_idx: 0,
        };
        let h_old = db.frame_hash(k1).unwrap();
        assert_eq!(db.frame_hash(k2).unwrap(), h_old);
        assert_eq!(db.find_by_hash(h_old).unwrap(), Some(k1));
        let text2 = db.get_frame_text(k2).unwrap();
        db.set_trajectory_units(1, serde_json::json!({"length": "bohr", "energy": "eV"}))
            .unwrap();
        let text2_after = db.get_frame_text(k2).unwrap();
        assert_eq!(text2_after, text2);
        assert_eq!(db.frame_hash(k2).unwrap(), h_old);
        assert_eq!(hash_frame_bytes(text2_after.as_bytes()), h_old);
        assert_eq!(
            db.find_by_hash(h_old).unwrap(),
            Some(k2),
            "the hash posting must move to the frame that still stores those bytes"
        );
        let h_new = db.frame_hash(k1).unwrap();
        assert_ne!(h_new, h_old);
        assert_eq!(db.find_by_hash(h_new).unwrap(), Some(k1));
        assert_eq!(
            h_new,
            hash_frame_bytes(db.get_frame_text(k1).unwrap().as_bytes())
        );
    }

    #[test]
    fn hash_index_drops_sole_frame_hash_after_unit_change() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        let k1 = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        let h_old = db.frame_hash(k1).unwrap();
        db.set_trajectory_units(1, serde_json::json!({"length": "bohr", "energy": "eV"}))
            .unwrap();
        let h_new = db.frame_hash(k1).unwrap();
        assert_ne!(h_new, h_old);
        assert_eq!(db.find_by_hash(h_old).unwrap(), None);
        assert_eq!(db.find_by_hash(h_new).unwrap(), Some(k1));
    }

    #[test]
    fn ingest_directory_units_stamps_canonical() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cons");
        std::fs::create_dir(&src).unwrap();
        std::fs::copy(fixture("tiny_cuh2.con"), src.join("a.con")).unwrap();
        let db = ConCorpus::open(dir.path().join("db")).unwrap();
        let n = db
            .ingest_directory_units(
                &src,
                1,
                Some(serde_json::json!({"length":"A","energy":"ev"})),
            )
            .unwrap();
        assert_eq!(n.len(), 1);
        let u = db
            .frame_units(FrameKey {
                traj_id: 1,
                frame_idx: 0,
            })
            .unwrap()
            .unwrap();
        assert_eq!(u["length"], "angstrom");
        assert_eq!(u["energy"], "eV");
    }

    #[test]
    fn readonly_open_and_pack_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let key = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        let key1 = FrameKey {
            traj_id: 1,
            frame_idx: 1,
        };
        let packed = {
            let db = ConCorpus::open(dir.path()).unwrap();
            db.append_trajectory_path(1, fixture("tiny_multi_cuh2.con"))
                .unwrap();
            let packed = db.pack_frame(key).unwrap();
            db.close();
            packed
        };
        let decoded = crate::cooked_soa::CookedSoa::decode(&packed).unwrap();
        assert!(decoded.natoms >= 1);

        let ro = ConCorpus::open_readonly(dir.path()).unwrap();
        let packed2 = ro.pack_frame(key).unwrap();
        assert_eq!(packed, packed2);
        let batch = ro.pack_frames(&[key, key1]).unwrap();
        let parts = crate::cooked_soa::decode_batch(&batch).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], packed);
        let d1 = crate::cooked_soa::CookedSoa::decode(&parts[1]).unwrap();
        assert!((d1.positions[2][0] - 8.8549).abs() < 1e-4);
        assert!(ConCorpus::open_readonly("/no/such/corpus-dir-readonly").is_err());
        assert!(ro
            .append_trajectory_path(9, fixture("tiny_cuh2.con"))
            .is_err());
    }

    #[test]
    fn workflow_metatrain_extxyz_export() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path().join("corpus")).unwrap();
        let ingested = db.ingest_directory(fixtures_dir(), 1).unwrap();
        assert!(ingested.len() >= 3);

        let keys = db
            .select(
                &Select::new()
                    .require_symbol("Cu")
                    .natoms_range(1, 10_000)
                    .limit(50),
            )
            .unwrap();
        assert!(!keys.is_empty());

        let uniq = db
            .unique_frame_keys(&Select::new().require_symbol("Cu"))
            .unwrap();
        assert!(!uniq.is_empty());

        let xyz = dir.path().join("train_subset.xyz");
        let n = db.export_extxyz(&uniq, &xyz, "energy").unwrap();
        assert_eq!(n, uniq.len());
        let text = std::fs::read_to_string(&xyz).unwrap();
        assert!(text.contains("Lattice="));
        assert!(text.contains("Properties="));
        assert!(text.lines().any(|l| l.trim_start().starts_with("Cu ")));
        let err = db.export_extxyz(&uniq, &xyz, "energy").unwrap_err();
        assert!(err.to_string().contains("dest exists"), "{err}");
        let missing = dir.path().join("missing_key.xyz");
        let bad = db.export_extxyz(
            &[FrameKey {
                traj_id: 99,
                frame_idx: 0,
            }],
            &missing,
            "energy",
        );
        assert!(bad.is_err());
        assert!(!missing.exists());
    }

    #[test]
    fn open_refuses_sharded_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sharded");
        crate::ShardedConCorpus::open(&root, 2).unwrap();
        assert!(root.join("shards.json").is_file());
        match ConCorpus::open(&root) {
            Ok(_) => panic!("expected sharded-root refuse"),
            Err(err) => assert!(err.to_string().contains("sharded root"), "{err}"),
        }
        assert!(!root.join("data.mdb").exists());
    }

    #[test]
    fn workflow_dedup_identical_ingest() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let f = fixture("tiny_cuh2.con");
        db.append_trajectory_path(1, &f).unwrap();
        db.append_trajectory_path(2, &f).unwrap();
        let k1 = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        let k2 = FrameKey {
            traj_id: 2,
            frame_idx: 0,
        };
        let h1 = db.frame_hash(k1).unwrap();
        let h2 = db.frame_hash(k2).unwrap();
        assert_eq!(h1, h2);
        assert_eq!(db.find_by_hash(h1).unwrap(), Some(k1));
        let uniq = db.unique_frame_keys(&Select::new()).unwrap();
        assert!(uniq.contains(&k1));
        assert!(!uniq.contains(&k2));
    }

    #[test]
    fn metadata_indexes_forces_velocities_energy() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        db.append_trajectory_path(2, fixture("tiny_cuh2_forces.con"))
            .unwrap();
        db.append_trajectory_path(3, fixture("tiny_cuh2.convel"))
            .unwrap();
        db.append_trajectory_path(4, fixture("tiny_cuh2_vel_forces.con"))
            .unwrap();

        let forces = db.select(&Select::new().require_forces()).unwrap();
        assert!(forces.iter().any(|k| k.traj_id == 2));
        assert!(forces.iter().any(|k| k.traj_id == 4));
        assert!(!forces.iter().any(|k| k.traj_id == 1));

        let vels = db.select(&Select::new().require_velocities()).unwrap();
        assert!(vels.iter().any(|k| k.traj_id == 3));
        assert!(vels.iter().any(|k| k.traj_id == 4));

        let both = db
            .select(&Select::new().require_forces().require_velocities())
            .unwrap();
        assert!(both.iter().any(|k| k.traj_id == 4));
        assert!(!both.iter().any(|k| k.traj_id == 2));

        let with_e = db.select(&Select::new().require_energy()).unwrap();
        assert!(with_e.iter().any(|k| k.traj_id == 2));
        assert!(with_e.iter().any(|k| k.traj_id == 4));
        assert!(!with_e.iter().any(|k| k.traj_id == 1));

        let in_range = db
            .select(&Select::new().energy_range(-43.0, -42.0).require_forces())
            .unwrap();
        assert!(in_range.iter().any(|k| k.traj_id == 2));
        let miss = db.select(&Select::new().energy_range(0.0, 1.0)).unwrap();
        assert!(miss.is_empty());
    }

    #[test]
    fn composition_and_fmax_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        db.append_trajectory_path(2, fixture("tiny_cuh2_forces.con"))
            .unwrap();
        db.append_trajectory_path(3, fixture("sulfolene.con"))
            .unwrap();

        let formula = db
            .frame_formula(FrameKey {
                traj_id: 1,
                frame_idx: 0,
            })
            .unwrap();
        assert_eq!(formula, "Cu:2|H:2");

        let exact = db
            .select(&Select::new().exact_composition("Cu:2|H:2"))
            .unwrap();
        assert!(exact.iter().any(|k| k.traj_id == 1));
        assert!(exact.iter().any(|k| k.traj_id == 2));
        assert!(!exact.iter().any(|k| k.traj_id == 3));

        let cu2 = db
            .select(&Select::new().element_exact("Cu", 2).element_exact("H", 2))
            .unwrap();
        assert_eq!(cu2.len(), exact.len());

        let cu_min2 = db.select(&Select::new().element_min("Cu", 2)).unwrap();
        assert!(cu_min2.iter().any(|k| k.traj_id == 1));

        let wrong = db.select(&Select::new().exact_composition("Fe:1")).unwrap();
        assert!(wrong.is_empty());

        let fr_f = db
            .get_frame(FrameKey {
                traj_id: 2,
                frame_idx: 0,
            })
            .unwrap();
        let expected_fmax = frame_fmax(&fr_f).expect("forces fixture has fmax");
        let in_fmax = db
            .select(
                &Select::new()
                    .require_forces()
                    .fmax_range(0.0, expected_fmax + 1e-6),
            )
            .unwrap();
        assert!(in_fmax.iter().any(|k| k.traj_id == 2));
        assert!(!in_fmax.iter().any(|k| k.traj_id == 1));

        let too_small = db
            .select(&Select::new().fmax_range(0.0, expected_fmax * 0.0 - 1.0))
            .unwrap();
        // negative max excludes all positive fmax postings that are > hi; lo>hi may be empty
        let impossible = db
            .select(&Select::new().fmax_range(1e9, 1e9 + 1.0))
            .unwrap();
        assert!(impossible.is_empty());
        let _ = too_small;
    }

    #[test]
    fn reindex_and_append_frames() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        db.append_trajectory_path(2, fixture("tiny_cuh2_forces.con"))
            .unwrap();

        let before = db
            .select(&Select::new().exact_composition("Cu:2|H:2"))
            .unwrap();
        assert!(!before.is_empty());

        let n = db.reindex().unwrap();
        assert!(n >= 2);
        let after = db
            .select(&Select::new().exact_composition("Cu:2|H:2"))
            .unwrap();
        assert_eq!(before, after);

        let fr = db
            .get_frame(FrameKey {
                traj_id: 1,
                frame_idx: 0,
            })
            .unwrap();
        let n2 = db
            .append_trajectory_frames(10, std::slice::from_ref(&fr), "mem")
            .unwrap();
        assert_eq!(n2, 1);
        let mem = db
            .select(&Select::new().trajectory(10).exact_composition("Cu:2|H:2"))
            .unwrap();
        assert_eq!(mem.len(), 1);

        let n3 = db.extend_trajectory_frames(10, &[fr], "mem-ext").unwrap();
        assert_eq!(n3, 2);
    }

    #[test]
    fn extend_trajectory_path_creates_then_appends() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let path = fixture("tiny_cuh2.con");
        let n1 = db.extend_trajectory_path(3, &path).unwrap();
        assert!(n1 >= 1);
        let n2 = db.extend_trajectory_path(3, &path).unwrap();
        assert_eq!(n2, n1 * 2);
    }

    #[test]
    fn reindex_twice_stable() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("tiny_cuh2_forces.con"))
            .unwrap();
        let a = db.reindex().unwrap();
        let keys1 = db.select(&Select::new().require_forces()).unwrap();
        let b = db.reindex().unwrap();
        let keys2 = db.select(&Select::new().require_forces()).unwrap();
        assert_eq!(a, b);
        assert_eq!(keys1, keys2);
    }

    #[test]
    fn batch_touch_and_texts() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let n = db
            .append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        assert!(n >= 1);
        let (total, checksum) = db.touch_trajectory_blobs(1, n).unwrap();
        assert!(total > 0);
        assert!(checksum > 0);
        let texts = db
            .get_frame_texts(&[FrameKey {
                traj_id: 1,
                frame_idx: 0,
            }])
            .unwrap();
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].len() as u64, total);
        // Checksum must depend on payload bytes (not only length).
        let mut expect = 0u64;
        for (i, b) in texts[0].as_bytes().iter().enumerate() {
            expect = expect.wrapping_add((*b as u64).wrapping_mul((i as u64).wrapping_add(1)));
        }
        assert_eq!(checksum, expect);
    }

    /// Concurrent threads append distinct traj IDs; prepare runs in parallel, LMDB commits serialize only.
    #[test]
    fn concurrent_writers_distinct_traj() {
        use std::sync::Arc;
        use std::thread;
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ConCorpus::open(dir.path()).unwrap());
        let text = std::fs::read_to_string(fixture("tiny_cuh2.con")).unwrap();
        let mut handles = Vec::new();
        for tid in 1u64..=8 {
            let db = Arc::clone(&db);
            let text = text.clone();
            handles.push(thread::spawn(move || {
                db.append_trajectory_str(tid, &text, format!("t{tid}"))
                    .unwrap()
            }));
        }
        let mut counts = Vec::new();
        for h in handles {
            counts.push(h.join().unwrap());
        }
        assert!(counts.iter().all(|&c| c >= 1));
        for tid in 1u64..=8 {
            let meta = db.traj_meta(tid).unwrap().expect("meta");
            assert_eq!(meta.n_frames, counts[(tid - 1) as usize]);
            let _ = db
                .get_frame_text(FrameKey {
                    traj_id: tid,
                    frame_idx: 0,
                })
                .unwrap();
        }
        let cu = db.select(&Select::new().require_symbol("Cu")).unwrap();
        assert_eq!(cu.len(), 8);
    }

    /// Multi-process: N OS processes each open the same env via CLI and select.
    #[test]
    fn multiproc_cli_concurrent_select() {
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let corpus = dir.path().join("mp_corpus");
        {
            let db = ConCorpus::open(&corpus).unwrap();
            db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
                .unwrap();
        }
        let Some(bin) = option_env!("CARGO_BIN_EXE_readcon-db") else {
            return;
        };
        let corpus_s = corpus.to_str().unwrap();
        let mut kids = Vec::new();
        for _ in 0..4 {
            kids.push(
                Command::new(bin)
                    .args(["select", corpus_s, "--symbol", "Cu"])
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .expect("spawn"),
            );
        }
        for mut c in kids {
            assert!(c.wait().unwrap().success());
        }
    }

    #[test]
    fn ase_competitive_mass_volume_pbc_meta_charge() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();

        // Frame A: Cu2H2 default cell from fixture path
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        let fr1 = db
            .get_frame(FrameKey {
                traj_id: 1,
                frame_idx: 0,
            })
            .unwrap();
        let mass1 = frame_total_mass(&fr1).expect("mass");
        let vol1 = frame_cell_volume(&fr1).expect("vol");

        // Frame B: inject metadata via rewrite
        let mut fr2 = fr1.clone();
        fr2.header.set_frame_index(7);
        fr2.header.set_time(1.5);
        fr2.header.set_timestep(0.25);
        fr2.header.set_neb_bead(2);
        fr2.header.set_neb_band(1);
        fr2.header.set_pbc([true, true, false]);
        fr2.header
            .metadata
            .insert("charge".into(), serde_json::json!(-1.0));
        fr2.header
            .metadata
            .insert("magmom".into(), serde_json::json!(2.0));
        // larger cell → larger volume
        fr2.header.boxl = [20.0, 20.0, 20.0];
        db.append_trajectory_frames(2, &[fr2], "meta").unwrap();

        let by_mass = db
            .select(&Select::new().mass_range(mass1 - 1e-6, mass1 + 1e-6))
            .unwrap();
        assert!(by_mass.iter().any(|k| k.traj_id == 1));

        let by_vol_small = db
            .select(&Select::new().volume_range(vol1 - 1.0, vol1 + 1.0))
            .unwrap();
        assert!(by_vol_small.iter().any(|k| k.traj_id == 1));
        assert!(!by_vol_small.iter().any(|k| k.traj_id == 2));

        let pbc_match = db.select(&Select::new().pbc([true, true, false])).unwrap();
        assert_eq!(pbc_match.len(), 1);
        assert_eq!(pbc_match[0].traj_id, 2);
        let pbc_miss = db.select(&Select::new().pbc([true, true, true])).unwrap();
        assert!(pbc_miss.is_empty());

        let fi = db
            .select(&Select::new().frame_index_range(7.0, 7.0))
            .unwrap();
        assert_eq!(
            fi,
            vec![FrameKey {
                traj_id: 2,
                frame_idx: 0
            }]
        );
        let fi_miss = db
            .select(&Select::new().frame_index_range(99.0, 100.0))
            .unwrap();
        assert!(fi_miss.is_empty());

        let bead = db.select(&Select::new().neb_bead_range(2.0, 2.0)).unwrap();
        assert_eq!(bead.len(), 1);
        let t = db.select(&Select::new().time_range(1.4, 1.6)).unwrap();
        assert_eq!(t.len(), 1);

        let dt = db
            .select(&Select::new().timestep_range(0.25, 0.25))
            .unwrap();
        assert_eq!(
            dt,
            vec![FrameKey {
                traj_id: 2,
                frame_idx: 0
            }]
        );
        let dt_miss = db.select(&Select::new().timestep_range(9.0, 10.0)).unwrap();
        assert!(dt_miss.is_empty());
        // traj 1 has no timestep metadata → must not satisfy a finite timestep window
        assert!(!dt.iter().any(|k| k.traj_id == 1));

        let band = db.select(&Select::new().neb_band_range(1.0, 1.0)).unwrap();
        assert_eq!(
            band,
            vec![FrameKey {
                traj_id: 2,
                frame_idx: 0
            }]
        );
        let band_miss = db
            .select(&Select::new().neb_band_range(99.0, 100.0))
            .unwrap();
        assert!(band_miss.is_empty());

        let ch = db.select(&Select::new().charge_range(-1.0, -1.0)).unwrap();
        assert_eq!(ch.len(), 1);
        let mm = db.select(&Select::new().magmom_range(2.0, 2.0)).unwrap();
        assert_eq!(mm.len(), 1);
        let ch_miss = db.select(&Select::new().charge_range(0.0, 0.0)).unwrap();
        assert!(ch_miss.is_empty());

        let n = db.reindex().unwrap();
        assert!(n >= 2);
        let after = db
            .select(&Select::new().frame_index_range(7.0, 7.0))
            .unwrap();
        assert_eq!(after.len(), 1);
        let after_dt = db
            .select(&Select::new().timestep_range(0.25, 0.25))
            .unwrap();
        assert_eq!(after_dt.len(), 1);
        let after_band = db.select(&Select::new().neb_band_range(1.0, 1.0)).unwrap();
        assert_eq!(after_band.len(), 1);

        // still composition
        let form = db
            .select(&Select::new().exact_composition("Cu:2|H:2"))
            .unwrap();
        assert!(form.len() >= 2);
    }

    #[test]
    fn positions_f64_matches_per_atom_coordinates() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let key = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        let frame = db.get_frame(key).unwrap();
        let column = frame
            .positions
            .f64_rows3()
            .expect("parsed positions are a float64 row-major column");
        let block = db.positions_f64(key).unwrap();
        assert_eq!(block, column);
        assert_eq!(block.len(), frame.atom_data.len() * 3);
        for i in 0..frame.atom_data.len() {
            assert_eq!(block[3 * i], frame.x_at(i));
            assert_eq!(block[3 * i + 1], frame.y_at(i));
            assert_eq!(block[3 * i + 2], frame.z_at(i));
        }

        db.cook_frame(key).unwrap();
        assert_eq!(db.positions_f64(key).unwrap(), block);

        let mut projected = frame.clone();
        let dtypes = readcon_core::storage_dtype::StorageDtypes {
            positions: readcon_core::storage_dtype::ElementKind::Float32,
            ..readcon_core::storage_dtype::StorageDtypes::default()
        };
        projected.project_storage_dtypes(&dtypes);
        assert_eq!(
            projected.positions.kind(),
            readcon_core::storage_dtype::ElementKind::Float32
        );
        assert!(projected.positions.f64_rows3().is_none());
        let gathered = positions_column_f64(&projected);
        assert_eq!(gathered.len(), projected.atom_data.len() * 3);
        for i in 0..projected.atom_data.len() {
            assert_eq!(gathered[3 * i], projected.x_at(i));
            assert_eq!(gathered[3 * i + 1], projected.y_at(i));
            assert_eq!(gathered[3 * i + 2], projected.z_at(i));
        }
    }

    fn assert_materialized_matches_frame(got: &MaterializedRead, frame: &ConFrame) {
        assert_eq!(got.n_frames, 1);
        assert_eq!(got.n_atoms as usize, frame.atom_data.len());
        assert_eq!(got.positions.len(), frame.atom_data.len() * 3);
        for i in 0..frame.atom_data.len() {
            let xyz = frame.xyz_at(i);
            assert_eq!(got.positions[3 * i], xyz[0]);
            assert_eq!(got.positions[3 * i + 1], xyz[1]);
            assert_eq!(got.positions[3 * i + 2], xyz[2]);
            assert_eq!(got.positions[3 * i], frame.x_at(i));
            assert_eq!(got.positions[3 * i + 1], frame.y_at(i));
            assert_eq!(got.positions[3 * i + 2], frame.z_at(i));
        }
        let mut symbols = Vec::new();
        for (sym, count) in &got.symbol_runs[0] {
            for _ in 0..*count {
                symbols.push(sym.clone());
            }
        }
        assert_eq!(symbols.len(), frame.atom_data.len());
        for (i, atom) in frame.atom_data.iter().enumerate() {
            assert_eq!(symbols[i], atom.symbol.as_ref());
        }
        let cell = frame.header.cell_matrix();
        assert_eq!(got.cells.len(), 9);
        for (row, line) in cell.iter().enumerate() {
            for (col, value) in line.iter().enumerate() {
                assert_eq!(got.cells[row * 3 + col], *value);
            }
        }
        assert_eq!(got.cells[0], frame.header.boxl[0]);
        assert_eq!(got.cells[4], frame.header.boxl[1]);
        assert_eq!(got.cells[8], frame.header.boxl[2]);
    }

    #[test]
    fn read_arrays_matches_get_frame_cooked_and_uncooked() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let plain = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        let moving = FrameKey {
            traj_id: 2,
            frame_idx: 0,
        };
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        db.append_trajectory_path(2, fixture("tiny_cuh2_vel_forces.con"))
            .unwrap();

        assert!(db.get_cooked_soa_bytes(plain).unwrap().is_none());
        let plain_frame = db.get_frame(plain).unwrap();
        let uncooked = db.read_materialized(1, Some(0)).unwrap();
        assert_materialized_matches_frame(&uncooked, &plain_frame);
        assert!(!uncooked.forces_set);
        assert!(!uncooked.velocities_set);
        let whole = db.read_materialized(1, None).unwrap();
        assert_eq!(whole.positions, uncooked.positions);
        assert_eq!(whole.symbol_runs, uncooked.symbol_runs);
        assert_eq!(whole.cells, uncooked.cells);
        let spanned = db.read_materialized_span(1, None, Some((0, 0))).unwrap();
        assert_eq!(spanned.positions, uncooked.positions);

        db.cook_frame(plain).unwrap();
        db.cook_frame(moving).unwrap();
        let plain_blob = db.get_cooked_soa_bytes(plain).unwrap().unwrap();
        assert!(crate::cooked_soa::MaterializedFrame::from_blob(&plain_blob).is_some());
        let cooked = db.read_materialized(1, Some(0)).unwrap();
        assert_materialized_matches_frame(&cooked, &plain_frame);
        assert_eq!(cooked.positions, uncooked.positions);
        assert_eq!(cooked.symbol_runs, uncooked.symbol_runs);
        assert_eq!(cooked.cells, uncooked.cells);

        let moving_frame = db.get_frame(moving).unwrap();
        let moving_read = db.read_materialized(2, Some(0)).unwrap();
        assert_materialized_matches_frame(&moving_read, &moving_frame);
        assert!(moving_read.forces_set);
        assert!(moving_read.velocities_set);
        assert_eq!(
            moving_read.energy,
            vec![moving_frame.header.energy().unwrap()]
        );
        assert_eq!(moving_read.energy_set, vec![true]);

        let legacy = crate::cooked_soa::numeric_only_blob(&plain_blob).unwrap();
        assert!(crate::cooked_soa::MaterializedFrame::from_blob(&legacy).is_none());
        {
            let _gate = db.write_guard();
            let mut wtxn = db.env.write_txn().unwrap();
            let fk_b = plain.to_bytes();
            db.frames_soa
                .put(&mut wtxn, &fk_b[..], &legacy[..])
                .unwrap();
            wtxn.commit().unwrap();
        }
        let fallback = db.read_materialized(1, Some(0)).unwrap();
        assert_materialized_matches_frame(&fallback, &plain_frame);

        db.cook_frame(plain).unwrap();
        let kept = db.read_materialized(1, Some(0)).unwrap();
        {
            let _gate = db.write_guard();
            let mut wtxn = db.env.write_txn().unwrap();
            let fk_b = plain.to_bytes();
            db.frames
                .put(&mut wtxn, &fk_b[..], b"not a con frame")
                .unwrap();
            wtxn.commit().unwrap();
        }
        assert!(db.get_frame(plain).is_err());
        let from_blob = db.read_materialized(1, Some(0)).unwrap();
        assert_eq!(from_blob.positions, kept.positions);
        assert_eq!(from_blob.symbol_runs, kept.symbol_runs);
        assert_eq!(from_blob.cells, kept.cells);
        assert_eq!(from_blob.masses, kept.masses);
        assert_eq!(from_blob.numbers, kept.numbers);
        assert_eq!(from_blob.constraints, kept.constraints);
    }

    fn put_cooked(db: &ConCorpus, key: FrameKey, bytes: &[u8]) {
        let _gate = db.write_guard();
        let mut wtxn = db.env.write_txn().unwrap();
        let fk_b = key.to_bytes();
        db.frames_soa.put(&mut wtxn, &fk_b[..], bytes).unwrap();
        wtxn.commit().unwrap();
    }

    fn same_columns(got: &MaterializedRead, expect: &MaterializedRead) {
        assert_eq!(got.positions, expect.positions);
        assert_eq!(got.forces, expect.forces);
        assert_eq!(got.forces_set, expect.forces_set);
        assert_eq!(got.velocities, expect.velocities);
        assert_eq!(got.velocities_set, expect.velocities_set);
        assert_eq!(got.masses, expect.masses);
        assert_eq!(got.numbers, expect.numbers);
        assert_eq!(got.constraints, expect.constraints);
        assert_eq!(got.cells, expect.cells);
        assert_eq!(got.energy, expect.energy);
        assert_eq!(got.energy_set, expect.energy_set);
        assert_eq!(got.frame_index, expect.frame_index);
        assert_eq!(got.frame_index_set, expect.frame_index_set);
        assert_eq!(got.pbc, expect.pbc);
        assert_eq!(got.pbc_set, expect.pbc_set);
        assert_eq!(got.symbol_runs, expect.symbol_runs);
    }

    fn blob_is_consistent(frame: &crate::cooked_soa::MaterializedFrame) {
        let n = frame.n_atoms as usize;
        assert_eq!(frame.positions.len(), n * 3);
        assert_eq!(frame.masses.len(), n);
        assert_eq!(frame.numbers.len(), n);
        assert_eq!(frame.constraints.len(), n * 3);
        assert!(frame.forces.is_empty() || frame.forces.len() == n * 3);
        assert_eq!(frame.velocities.len(), n * 3);
        let mut covered = 0usize;
        for (sym, count) in &frame.symbol_runs {
            assert!(*count > 0);
            let z = u32::try_from(readcon_core::helpers::symbol_to_atomic_number(sym)).unwrap_or(0);
            let count_us = *count as usize;
            assert!(covered + count_us <= frame.numbers.len());
            assert!(frame.numbers[covered..covered + count_us]
                .iter()
                .all(|got| *got == z));
            covered += count_us;
        }
        assert_eq!(covered, n);
    }

    fn assert_served_or_parsed(
        db: &ConCorpus,
        key: FrameKey,
        bytes: &[u8],
        parsed: &MaterializedRead,
    ) {
        put_cooked(db, key, bytes);
        let got = db
            .read_materialized(key.traj_id, Some(key.frame_idx))
            .expect("mutated cooked blob still reads");
        match crate::cooked_soa::MaterializedFrame::from_blob(bytes) {
            None => same_columns(&got, parsed),
            Some(frame) => {
                blob_is_consistent(&frame);
                assert_eq!(got.positions, frame.positions);
                assert_eq!(got.symbol_runs, vec![frame.symbol_runs.clone()]);
                assert_eq!(got.numbers, frame.numbers);
                assert_eq!(got.masses, frame.masses);
                assert_eq!(got.constraints, frame.constraints);
                assert_eq!(got.cells, frame.cell.to_vec());
                assert_eq!(got.frame_index, vec![frame.frame_index]);
                assert_eq!(got.forces_set, !frame.forces.is_empty());
                assert_eq!(got.forces, frame.forces);
                assert_eq!(got.velocities, frame.velocities);
                assert_eq!(got.velocities_set, frame.velocities_set);
                assert_eq!(got.energy, vec![frame.energy]);
                assert_eq!(got.energy_set, vec![frame.energy_set]);
                assert_eq!(got.pbc, frame.pbc.to_vec());
                assert_eq!(got.pbc_set, vec![frame.pbc_set]);
            }
        }
    }

    fn species_tail(blob: &[u8]) -> usize {
        let mut needle = Vec::new();
        needle.extend_from_slice(&2u32.to_le_bytes());
        needle.extend_from_slice(&2u32.to_le_bytes());
        needle.extend_from_slice(&2u16.to_le_bytes());
        needle.extend_from_slice(b"Cu");
        blob.windows(needle.len())
            .rposition(|window| window == needle.as_slice())
            .expect("Cu run")
    }

    #[test]
    fn inconsistent_cooked_blob_falls_back_to_stored_con() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let key = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        let parsed = db.read_materialized(1, Some(0)).unwrap();
        db.cook_frame(key).unwrap();
        let blob = db.get_cooked_soa_bytes(key).unwrap().unwrap();
        let at = species_tail(&blob);

        let mut shortened = blob.clone();
        shortened[at..at + 4].copy_from_slice(&1u32.to_le_bytes());
        shortened[at + 4..at + 8].copy_from_slice(&4u32.to_le_bytes());
        assert!(crate::cooked_soa::MaterializedFrame::from_blob(&shortened).is_none());
        assert_served_or_parsed(&db, key, &shortened, &parsed);
        let got = db.read_materialized(1, Some(0)).unwrap();
        assert_eq!(got.numbers, vec![29, 29, 1, 1]);
        assert_eq!(
            got.symbol_runs,
            vec![vec![("Cu".to_string(), 2), ("H".to_string(), 2)]]
        );

        let mut garbage = blob.clone();
        garbage.push(0xab);
        assert!(crate::cooked_soa::MaterializedFrame::from_blob(&garbage).is_none());
        assert_served_or_parsed(&db, key, &garbage, &parsed);

        let mut huge = blob.clone();
        huge[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(crate::cooked_soa::MaterializedFrame::from_blob(&huge).is_none());
        assert_served_or_parsed(&db, key, &huge, &parsed);

        for len in 0..blob.len() {
            assert!(crate::cooked_soa::MaterializedFrame::from_blob(&blob[..len]).is_none());
            assert_served_or_parsed(&db, key, &blob[..len], &parsed);
        }
        for index in 0..blob.len() {
            for delta in [1u8, 0xff] {
                let mut edited = blob.clone();
                edited[index] = edited[index].wrapping_add(delta);
                assert_served_or_parsed(&db, key, &edited, &parsed);
            }
        }
    }

    fn edit_field(
        blob: &[u8],
        changed: impl Fn(
            &crate::cooked_soa::MaterializedFrame,
            &crate::cooked_soa::MaterializedFrame,
        ) -> bool,
    ) -> Vec<u8> {
        let original = crate::cooked_soa::MaterializedFrame::from_blob(blob).expect("cooked");
        for index in 0..blob.len() {
            for delta in [1u8, 0xff] {
                let mut edited = blob.to_vec();
                edited[index] = edited[index].wrapping_add(delta);
                let Some(frame) = crate::cooked_soa::MaterializedFrame::from_blob(&edited) else {
                    continue;
                };
                if frame.positions != original.positions
                    || frame.symbol_runs != original.symbol_runs
                {
                    continue;
                }
                if changed(&frame, &original) {
                    return edited;
                }
            }
        }
        panic!("no decodable edit changed the field");
    }

    #[test]
    fn cooked_edit_serves_corrupted_force_velocity_energy_and_pbc() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let key = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        db.append_trajectory_path(1, fixture("tiny_cuh2_vel_forces.con"))
            .unwrap();
        let parsed = db.read_materialized(1, Some(0)).unwrap();
        db.cook_frame(key).unwrap();
        let blob = db.get_cooked_soa_bytes(key).unwrap().unwrap();
        assert!(parsed.forces_set);
        assert!(parsed.velocities_set);
        assert_eq!(parsed.energy_set, vec![true]);

        let force = edit_field(&blob, |frame, original| frame.forces != original.forces);
        let force_frame = crate::cooked_soa::MaterializedFrame::from_blob(&force).unwrap();
        assert_ne!(force_frame.forces, parsed.forces);
        assert_served_or_parsed(&db, key, &force, &parsed);
        let served = db.read_materialized(1, Some(0)).unwrap();
        assert_eq!(served.forces, force_frame.forces);
        assert_ne!(served.forces, parsed.forces);

        let velocity = edit_field(&blob, |frame, original| {
            frame.velocities != original.velocities
        });
        let velocity_frame = crate::cooked_soa::MaterializedFrame::from_blob(&velocity).unwrap();
        assert_ne!(velocity_frame.velocities, parsed.velocities);
        assert_served_or_parsed(&db, key, &velocity, &parsed);

        let energy = edit_field(&blob, |frame, original| frame.energy != original.energy);
        let energy_frame = crate::cooked_soa::MaterializedFrame::from_blob(&energy).unwrap();
        assert_ne!(energy_frame.energy, parsed.energy[0]);
        assert_served_or_parsed(&db, key, &energy, &parsed);

        let pbc = edit_field(&blob, |frame, original| {
            frame.pbc != original.pbc || frame.pbc_set != original.pbc_set
        });
        let pbc_frame = crate::cooked_soa::MaterializedFrame::from_blob(&pbc).unwrap();
        assert!(pbc_frame.pbc != parsed.pbc.as_slice() || pbc_frame.pbc_set != parsed.pbc_set[0]);
        assert_served_or_parsed(&db, key, &pbc, &parsed);
    }

    #[test]
    fn frame_index_above_f64_mantissa_agrees_on_both_paths() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let text = std::fs::read_to_string(fixture("tiny_cuh2.con")).unwrap();
        let mut fr = readcon_core::iterators::ConFrameIterator::new(&text)
            .next()
            .unwrap()
            .unwrap();
        let big = (1u64 << 53) + 3;
        assert_ne!(big as f64 as u64, big);
        fr.header.set_frame_index(big);
        db.append_trajectory_frames(1, std::slice::from_ref(&fr), "mem")
            .unwrap();
        let key = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        assert_eq!(db.get_frame(key).unwrap().header.frame_index(), Some(big));
        let parsed = db.read_materialized(1, Some(0)).unwrap();
        assert_eq!(parsed.frame_index, vec![big]);
        assert_eq!(parsed.frame_index_set, vec![true]);
        db.cook_frame(key).unwrap();
        let cooked = db.read_materialized(1, Some(0)).unwrap();
        assert_eq!(cooked.frame_index, vec![big]);
        assert_eq!(cooked.frame_index_set, vec![true]);
        assert_eq!(cooked.positions, parsed.positions);
    }

    #[test]
    fn read_materialized_edge_cases_and_mixed_forces_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();

        let empty = db.read_materialized(99, None).unwrap();
        assert_eq!(empty.n_frames, 0);
        assert_eq!(empty.n_atoms, 0);
        assert!(!empty.forces_set);
        assert!(!empty.velocities_set);
        assert!(empty.positions.is_empty());
        assert!(db.read_materialized(99, Some(0)).is_err());

        let plain = std::fs::read_to_string(fixture("tiny_cuh2.con")).unwrap();
        let forced = std::fs::read_to_string(fixture("tiny_cuh2_forces.con")).unwrap();
        let vel_forced = std::fs::read_to_string(fixture("tiny_cuh2_vel_forces.con")).unwrap();
        let sulfolene = std::fs::read_to_string(fixture("sulfolene.con")).unwrap();

        // Plain then forced: forces must not allocate after forces_set becomes false.
        db.append_trajectory_str(1, &plain, "plain.con").unwrap();
        db.extend_trajectory_str(1, &forced, "forced.con").unwrap();
        db.extend_trajectory_str(1, &vel_forced, "vf.con").unwrap();
        let un_1 = db.read_materialized(1, None).unwrap();
        assert_eq!(un_1.n_frames, 3);
        assert!(!un_1.forces_set);
        assert!(un_1.forces.is_empty());
        assert_eq!(un_1.forces.capacity(), 0);
        assert!(!un_1.velocities_set);

        // Mix cooked (frame 0), legacy numeric-only (frame 1), and uncooked (frame 2).
        let k0 = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        let k1 = FrameKey {
            traj_id: 1,
            frame_idx: 1,
        };
        db.cook_frame(k0).unwrap();
        db.cook_frame(k1).unwrap();
        let b1 = db.get_cooked_soa_bytes(k1).unwrap().unwrap();
        let legacy1 = crate::cooked_soa::numeric_only_blob(&b1).unwrap();
        put_cooked(&db, k1, &legacy1);
        let mixed_tier = db.read_materialized(1, None).unwrap();
        same_columns(&mixed_tier, &un_1);
        assert_eq!(mixed_tier.forces.capacity(), 0);

        // Forced then plain: accumulated forces buffer must be released.
        db.append_trajectory_str(2, &forced, "forced.con").unwrap();
        db.extend_trajectory_str(2, &plain, "plain.con").unwrap();
        let un_2 = db.read_materialized(2, None).unwrap();
        assert_eq!(un_2.n_frames, 2);
        assert!(!un_2.forces_set);
        assert!(un_2.forces.is_empty());
        assert_eq!(un_2.forces.capacity(), 0);

        // Inverted span is empty; sub-span covering forced frames has forces.
        let inv = db.read_materialized_span(1, None, Some((2, 1))).unwrap();
        assert_eq!(inv.n_frames, 0);
        let sub = db.read_materialized_span(1, None, Some((1, 2))).unwrap();
        assert_eq!(sub.n_frames, 2);
        assert!(sub.forces_set);
        assert_eq!(sub.forces.len(), 2 * 4 * 3);

        // Mixed atom counts fail cleanly.
        db.append_trajectory_str(3, &plain, "plain.con").unwrap();
        db.extend_trajectory_str(3, &sulfolene, "sulfolene.con")
            .unwrap();
        assert!(db.read_materialized(3, None).is_err());
    }

    #[test]
    fn cooked_soa_roundtrip_and_authority() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let key = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        // default: no cooked
        assert!(db.get_cooked_soa_bytes(key).unwrap().is_none());
        let pos_via_parse = db.get_positions(key).unwrap();
        let fr = db.get_frame(key).unwrap();
        let coords: Vec<_> = (0..fr.atom_data.len()).map(|i| fr.xyz_at(i)).collect();
        assert_eq!(pos_via_parse, coords);

        let text_before = db.get_frame_text(key).unwrap();
        let h_before = db.frame_hash(key).unwrap();
        let nbytes = db.cook_frame(key).unwrap();
        assert!(nbytes > 0);
        let cooked = db.get_cooked_soa(key).unwrap().expect("cooked present");
        let coords: Vec<_> = (0..fr.atom_data.len()).map(|i| fr.xyz_at(i)).collect();
        assert_eq!(cooked.natoms as usize, coords.len());
        assert_eq!(cooked.positions, coords);
        // CON authority unchanged
        assert_eq!(db.get_frame_text(key).unwrap(), text_before);
        assert_eq!(db.frame_hash(key).unwrap().to_bytes(), h_before.to_bytes());
        assert_eq!(db.find_by_hash(h_before).unwrap(), Some(key));
        let pos_cooked = db.get_positions(key).unwrap();
        assert_eq!(pos_cooked, cooked.positions);

        // select still works
        let keys = db.select(&Select::new().require_symbol("Cu")).unwrap();
        assert!(keys.contains(&key));

        // reindex ignores cooked; text still selects
        db.reindex().unwrap();
        assert!(db.get_cooked_soa(key).unwrap().is_some());
        assert!(db
            .select(&Select::new().require_symbol("Cu"))
            .unwrap()
            .contains(&key));

        // delete cooked → fallback parse
        db.delete_cooked_soa(key).unwrap();
        assert!(db.get_cooked_soa_bytes(key).unwrap().is_none());
        let pos_again = db.get_positions(key).unwrap();
        assert_eq!(pos_again, pos_via_parse);
        assert_eq!(db.get_frame_text(key).unwrap(), text_before);
    }

    #[test]
    fn cooked_soa_forces_and_cook_on_ingest() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path_cook(3, fixture("tiny_cuh2_forces.con"), true)
            .unwrap();
        let key = FrameKey {
            traj_id: 3,
            frame_idx: 0,
        };
        assert!(db.get_cooked_soa_bytes(key).unwrap().is_some());
        let fr = db.get_frame(key).unwrap();
        let forces = db.get_forces(key).unwrap().expect("forces");
        for (i, a) in fr.atom_data.iter().enumerate() {
            if let Some(f) = a.force() {
                assert_eq!(forces[i], f);
            }
        }
        // corrupt cooked → fallback
        {
            let _gate = db.write_guard();
            let mut wtxn = db.env.write_txn().unwrap();
            let fk_b = key.to_bytes();
            db.frames_soa
                .put(&mut wtxn, &fk_b[..], b"XXXX_not_valid")
                .unwrap();
            wtxn.commit().unwrap();
        }
        assert!(db.get_cooked_soa(key).unwrap().is_none());
        let pos = db.get_positions(key).unwrap();
        assert_eq!(pos.len(), fr.atom_data.len());
        assert_eq!(pos[0], fr.xyz_at(0));
    }

    #[test]
    fn cooked_soa_recook_all() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        db.append_trajectory_path(2, fixture("tiny_cuh2_forces.con"))
            .unwrap();
        let n = db.recook_all().unwrap();
        assert_eq!(n, 2);
        assert!(db
            .get_cooked_soa(FrameKey {
                traj_id: 1,
                frame_idx: 0
            })
            .unwrap()
            .is_some());
        assert!(db
            .get_cooked_soa(FrameKey {
                traj_id: 2,
                frame_idx: 0
            })
            .unwrap()
            .is_some());
    }

    /// RCSO cannot stand in for missing CON text (not fully equivalent).
    #[test]
    fn cooked_soa_cannot_replace_missing_frames_text() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let key = FrameKey {
            traj_id: 9,
            frame_idx: 0,
        };
        db.append_trajectory_path_cook(9, fixture("tiny_cuh2.con"), true)
            .unwrap();
        assert!(db.has_valid_cooked_soa(key).unwrap());
        let pos_ok = db.get_positions(key).unwrap();
        assert!(!pos_ok.is_empty());
        // Delete authoritative CON blob but leave RCSO (unsupported storage shape).
        {
            let _gate = db.write_guard();
            let mut wtxn = db.env.write_txn().unwrap();
            let fk_b = key.to_bytes();
            db.frames.delete(&mut wtxn, &fk_b[..]).unwrap();
            wtxn.commit().unwrap();
        }
        // Numeric tier may still decode RCSO...
        assert!(db.get_cooked_soa(key).unwrap().is_some());
        let pos_cooked_only = db.get_positions(key).unwrap();
        assert_eq!(pos_cooked_only, pos_ok);
        // ...but authority surfaces fail without CON text.
        assert!(db.get_frame_text(key).is_err());
        assert!(db.get_frame(key).is_err());
        // Hash reverse lookup still keyed off CON-era hash_by_frame may exist, but
        // reindex cannot rebuild without frames blob.
        assert!(db.frame_formula(key).is_err());
    }

    #[test]
    fn numeric_fast_path_matches_con_twice() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let key = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        db.append_trajectory_path(1, fixture("tiny_cuh2_forces.con"))
            .unwrap();
        let fr = db.get_frame(key).unwrap();
        let expect_pos: Vec<_> = (0..fr.atom_data.len()).map(|i| fr.xyz_at(i)).collect();
        let expect_f: Vec<_> = fr
            .atom_data
            .iter()
            .map(|a| a.force().unwrap_or([0.0; 3]))
            .collect();
        // Without cook: parse path
        assert_eq!(db.get_positions(key).unwrap(), expect_pos);
        assert_eq!(db.get_forces(key).unwrap().unwrap(), expect_f);
        db.cook_frame(key).unwrap();
        assert!(db.has_valid_cooked_soa(key).unwrap());
        // With cook: fast path must match CON-derived atoms (shipped API, not re-impl)
        assert_eq!(db.get_positions(key).unwrap(), expect_pos);
        assert_eq!(db.get_forces(key).unwrap().unwrap(), expect_f);
        let text = db.get_frame_text(key).unwrap();
        let h = db.frame_hash(key).unwrap();
        db.delete_cooked_soa(key).unwrap();
        assert_eq!(db.get_frame_text(key).unwrap(), text);
        assert_eq!(db.frame_hash(key).unwrap().to_bytes(), h.to_bytes());
        assert_eq!(db.get_positions(key).unwrap(), expect_pos);
    }

    /// Positions, forces, and velocities: CON parse and cooked extract must match.
    #[test]
    fn numeric_extract_velocities_match_con() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let key = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        db.append_trajectory_path(1, fixture("tiny_cuh2_vel_forces.con"))
            .unwrap();
        assert!(!db.has_valid_cooked_soa(key).unwrap());
        let fr = db.get_frame(key).unwrap();
        let expect_pos: Vec<_> = (0..fr.atom_data.len()).map(|i| fr.xyz_at(i)).collect();
        let expect_f: Vec<_> = fr
            .atom_data
            .iter()
            .map(|a| a.force().unwrap_or([0.0; 3]))
            .collect();
        let expect_v: Vec<_> = fr
            .atom_data
            .iter()
            .map(|a| a.velocity().unwrap_or([0.0; 3]))
            .collect();
        assert_eq!(db.get_positions(key).unwrap(), expect_pos);
        assert_eq!(db.get_forces(key).unwrap().unwrap(), expect_f);
        assert_eq!(db.get_velocities(key).unwrap().unwrap(), expect_v);
        assert!((expect_v[0][0] - 0.001234).abs() < 1e-12);
        let text = db.get_frame_text(key).unwrap();
        let h = db.frame_hash(key).unwrap();
        db.cook_frame(key).unwrap();
        assert!(db.has_valid_cooked_soa(key).unwrap());
        assert_eq!(db.get_positions(key).unwrap(), expect_pos);
        assert_eq!(db.get_forces(key).unwrap().unwrap(), expect_f);
        assert_eq!(db.get_velocities(key).unwrap().unwrap(), expect_v);
        assert_eq!(db.get_frame_text(key).unwrap(), text);
        assert_eq!(db.frame_hash(key).unwrap().to_bytes(), h.to_bytes());
        assert_eq!(db.find_by_hash(h).unwrap(), Some(key));
        db.delete_cooked_soa(key).unwrap();
        assert!(!db.has_valid_cooked_soa(key).unwrap());
        assert_eq!(db.get_positions(key).unwrap(), expect_pos);
        assert_eq!(db.get_forces(key).unwrap().unwrap(), expect_f);
        assert_eq!(db.get_velocities(key).unwrap().unwrap(), expect_v);
        assert_eq!(db.get_frame_text(key).unwrap(), text);
    }

    /// Valid disagreeing RCSO must win on getters; CON text and hash stay.
    #[test]
    fn numeric_extract_valid_rcso_skips_con_parse() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let key = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        let text = db.get_frame_text(key).unwrap();
        let h = db.frame_hash(key).unwrap();
        let mut fr = db.get_frame(key).unwrap();
        let con_x = fr.x_at(0);
        fr.set_x_at(0, 99.0);
        let poison = crate::cooked_soa::CookedSoa::encode_frame(&fr).unwrap();
        {
            let _gate = db.write_guard();
            let mut wtxn = db.env.write_txn().unwrap();
            let fk_b = key.to_bytes();
            db.frames_soa
                .put(&mut wtxn, &fk_b[..], &poison[..])
                .unwrap();
            wtxn.commit().unwrap();
        }
        assert!(db.has_valid_cooked_soa(key).unwrap());
        let pos = db.get_positions(key).unwrap();
        assert!(
            (pos[0][0] - 99.0).abs() < 1e-12,
            "valid RCSO must skip CON parse, got {}",
            pos[0][0]
        );
        assert!((con_x - 0.6394).abs() < 1e-4);
        assert_eq!(db.get_frame_text(key).unwrap(), text);
        assert_eq!(db.frame_hash(key).unwrap().to_bytes(), h.to_bytes());
    }

    #[test]
    fn trajectory_metadata_round_trips_and_survives_appends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c");
        let text = std::fs::read_to_string(fixture("tiny_cuh2.con")).unwrap();
        {
            let db = ConCorpus::open(&path).unwrap();
            db.append_trajectory_str(4, &text, "band").unwrap();
            assert_eq!(db.trajectory_metadata(4).unwrap(), None);
            let summary = serde_json::json!({"barrier_eV": 1.078, "oracle_calls": 85});
            db.set_trajectory_metadata(4, summary.clone()).unwrap();
            assert_eq!(db.trajectory_metadata(4).unwrap(), Some(summary.clone()));
            db.extend_trajectory_str(4, &text, "band").unwrap();
            let meta = db.traj_meta(4).unwrap().unwrap();
            assert_eq!(meta.metadata, Some(summary));
            assert_eq!(meta.source, "band");
            let replaced = serde_json::json!({"converged": true});
            db.set_trajectory_metadata(4, replaced).unwrap();
        }
        let db = ConCorpus::open_readonly(&path).unwrap();
        assert_eq!(
            db.trajectory_metadata(4).unwrap(),
            Some(serde_json::json!({"converged": true}))
        );
        assert!(matches!(
            db.trajectory_metadata(5),
            Err(Error::MissingFrame(_))
        ));
    }

    #[test]
    fn trajectory_metadata_rejects_non_objects_and_missing_trajectories() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path().join("c")).unwrap();
        let text = std::fs::read_to_string(fixture("tiny_cuh2.con")).unwrap();
        db.append_trajectory_str(0, &text, "band").unwrap();
        assert!(db
            .set_trajectory_metadata(0, serde_json::json!([1, 2]))
            .is_err());
        assert!(matches!(
            db.set_trajectory_metadata(9, serde_json::json!({})),
            Err(Error::MissingFrame(_))
        ));
        // A stored record without the field serializes as before.
        let meta = db.traj_meta(0).unwrap().unwrap();
        assert!(!serde_json::to_string(&meta).unwrap().contains("metadata"));
    }

    #[test]
    fn traj_meta_old_json_loads_without_topo_fields() {
        let m: TrajMeta = serde_json::from_str(r#"{"n_frames":3,"source":"a.con"}"#).unwrap();
        assert_eq!(m.n_frames, 3);
        assert_eq!(m.source, "a.con");
        assert!(m.topo_cutoff.is_none());
        assert!(m.topo_graph.is_none());
        assert!(m.topo_hops.is_none());
        assert!(m.topo_method.is_none());
        assert!(m.metadata.is_none());
    }

    fn seed_topo(db: &ConCorpus, fk: FrameKey, hex: &str) {
        let (idx, by) = db.require_topo_dbs().unwrap();
        let _gate = db.write_guard();
        let mut wtxn = db.env.write_txn().unwrap();
        db.put_topo_entry(&mut wtxn, idx, by, fk, hex).unwrap();
        wtxn.commit().unwrap();
    }

    fn stamp_traj_topo(db: &ConCorpus, tid: TrajId, method: &str, cutoff: f64) {
        let mut meta = db.traj_meta(tid).unwrap().expect("meta");
        meta.stamp_topo(cutoff, "cutoff", 2, method);
        let _gate = db.write_guard();
        let mut wtxn = db.env.write_txn().unwrap();
        let tid_key = tid.to_be_bytes();
        db.traj_meta
            .put(
                &mut wtxn,
                &tid_key[..],
                &serde_json::to_string(&meta).unwrap(),
            )
            .unwrap();
        wtxn.commit().unwrap();
    }

    #[test]
    fn select_topo_key_prefix_without_seams() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        let k0 = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        seed_topo(&db, k0, "abc123");
        let hits = db.select(&Select::new().topo_key("ABC123")).unwrap();
        assert_eq!(hits, vec![k0]);
        let miss = db.select(&Select::new().topo_key("00")).unwrap();
        assert!(miss.is_empty());
    }

    #[test]
    fn reindex_without_annotation_leaves_idx_topo_empty() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        let k0 = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        seed_topo(&db, k0, "abc123");
        assert_eq!(
            db.select(&Select::new().topo_key("abc123")).unwrap(),
            vec![k0]
        );
        db.reindex().unwrap();
        assert!(db
            .select(&Select::new().topo_key("abc123"))
            .unwrap()
            .is_empty());
        assert_eq!(db.frame_topo_key(k0).unwrap().as_deref(), Some("abc123"));
    }

    #[test]
    fn reindex_rebuilds_idx_topo_when_params_agree() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        db.append_trajectory_path(2, fixture("tiny_cuh2.con"))
            .unwrap();
        let k0 = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        let k1 = FrameKey {
            traj_id: 2,
            frame_idx: 0,
        };
        seed_topo(&db, k0, "deadbeef");
        seed_topo(&db, k1, "deadbeef");
        stamp_traj_topo(&db, 1, "nauty", 3.0);
        stamp_traj_topo(&db, 2, "nauty", 3.0);
        let (idx, _) = db.require_topo_dbs().unwrap();
        {
            let _gate = db.write_guard();
            let mut wtxn = db.env.write_txn().unwrap();
            idx.clear(&mut wtxn).unwrap();
            wtxn.commit().unwrap();
        }
        assert!(db
            .select(&Select::new().topo_key("deadbeef"))
            .unwrap()
            .is_empty());
        db.reindex().unwrap();
        let hits = db.select(&Select::new().topo_key("deadbeef")).unwrap();
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn reindex_refuses_mixed_methods() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        db.append_trajectory_path(2, fixture("tiny_cuh2.con"))
            .unwrap();
        stamp_traj_topo(&db, 1, "nauty", 3.0);
        stamp_traj_topo(&db, 2, "wl", 3.0);
        let err = db.reindex().unwrap_err().to_string();
        assert!(err.contains("mixed topology"), "{err}");
        let cu = db.select(&Select::new().require_symbol("Cu")).unwrap();
        assert_eq!(cu.len(), 2);
    }

    #[test]
    fn extend_preserves_topology_fields() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        stamp_traj_topo(&db, 1, "nauty", 3.0);
        let fr = db
            .get_frame(FrameKey {
                traj_id: 1,
                frame_idx: 0,
            })
            .unwrap();
        db.extend_trajectory_frames(1, &[fr], "extra").unwrap();
        let meta = db.traj_meta(1).unwrap().unwrap();
        assert_eq!(meta.n_frames, 2);
        assert_eq!(meta.topo_method.as_deref(), Some("nauty"));
        assert_eq!(meta.topo_cutoff, Some(3.0));
        assert_eq!(meta.topo_graph.as_deref(), Some("cutoff"));
        assert_eq!(meta.topo_hops, Some(2));
    }

    #[test]
    fn annotate_without_seams_names_command() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        let err = db
            .annotate_topology(AnnotateTopologyOpts::new(3.0).seams("/no/such/seams-binary"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("seams fingerprint"), "{err}");
    }

    #[test]
    fn find_by_topology_without_params_errors() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        let err = db
            .find_by_topology_path(fixture("tiny_cuh2.con"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("annotate-topology"), "{err}");
    }

    #[test]
    fn readonly_missing_topo_select_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        {
            let db = ConCorpus::open(dir.path()).unwrap();
            db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
                .unwrap();
            db.close();
        }
        let db = ConCorpus::open_readonly(dir.path()).unwrap();
        let hits = db.select(&Select::new().topo_key("abc")).unwrap();
        assert!(hits.is_empty());
    }

    fn seams_or_skip() -> Option<std::path::PathBuf> {
        match crate::topology::resolve_seams_binary(None) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("skipping topology seams test: {e}");
                None
            }
        }
    }

    fn permute_cu_rows(text: &str) -> String {
        let mut lines: Vec<&str> = text.lines().collect();
        let mut cu = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let t = line.trim_start();
            if t.starts_with("0.6394") || t.starts_with("3.1969") {
                cu.push(i);
            }
        }
        assert_eq!(cu.len(), 2, "expected two Cu coordinate rows");
        lines.swap(cu[0], cu[1]);
        let mut out = lines.join("\n");
        if text.ends_with('\n') {
            out.push('\n');
        }
        out
    }

    fn break_one_bond(text: &str) -> String {
        let mut fr = {
            let mut it = ConFrameIterator::new(text);
            it.next().unwrap().unwrap()
        };
        // Default seams typeI is the first atom type (Cu here). H-H is
        // inside 3 A but is not in that cutoff graph; displace a Cu.
        let cu = fr
            .atom_data
            .iter()
            .position(|a| a.symbol.as_ref() == "Cu")
            .expect("Cu");
        fr.set_z_at(cu, fr.z_at(cu) + 10.0);
        let mut buf = Cursor::new(Vec::new());
        {
            let mut w = ConFrameWriter::new(&mut buf);
            w.write_frame(&fr).unwrap();
        }
        String::from_utf8(buf.into_inner()).unwrap()
    }

    #[test]
    fn annotate_permutation_shares_hex_broken_does_not() {
        let Some(seams) = seams_or_skip() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("tiny_cuh2.con"))
            .unwrap();
        let n = db
            .annotate_topology(AnnotateTopologyOpts::new(3.0).seams(&seams))
            .unwrap();
        assert_eq!(n, 1);
        let k0 = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        let hex = db.frame_topo_key(k0).unwrap().expect("hex");
        assert!(!hex.is_empty());
        let meta = db.traj_meta(1).unwrap().unwrap();
        assert_eq!(meta.topo_cutoff, Some(3.0));
        assert_eq!(meta.topo_graph.as_deref(), Some("cutoff"));
        assert_eq!(meta.topo_hops, Some(2));
        assert!(meta.topo_method.is_some());

        let orig = std::fs::read_to_string(fixture("tiny_cuh2.con")).unwrap();
        let perm = permute_cu_rows(&orig);
        let broken = break_one_bond(&orig);
        let perm_hits = db.find_by_topology_text(&perm).unwrap();
        assert_eq!(perm_hits, vec![k0]);
        let broken_hits = db.find_by_topology_text(&broken).unwrap();
        assert!(
            broken_hits.is_empty(),
            "broken Cu-Cu bond must not share topology key, got {broken_hits:?}"
        );
        let sel = db.select(&Select::new().topo_key(&hex)).unwrap();
        assert_eq!(sel, vec![k0]);
    }

    fn raw_spans(path: &std::path::Path) -> Vec<String> {
        let raw = std::fs::read_to_string(path).unwrap();
        let mut it = ConFrameIterator::new(&raw);
        let mut out = Vec::new();
        loop {
            match it.next_with_raw_span(&raw) {
                None => break,
                Some(Ok((_, blob))) => out.push(blob.to_owned()),
                Some(Err(e)) => panic!("{e}"),
            }
        }
        out
    }

    #[test]
    fn zstd_round_trip_is_byte_exact_and_does_not_cook() {
        let path = fixture("sulfolene.con");
        let spans = raw_spans(&path);
        assert!(!spans.is_empty());
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let n = db.append_trajectory_path(1, &path).unwrap();
        assert_eq!(n as usize, spans.len());
        for (i, span) in spans.iter().enumerate() {
            let key = FrameKey {
                traj_id: 1,
                frame_idx: i as u32,
            };
            assert_eq!(db.get_frame_text(key).unwrap(), *span);
            let stored = db.stored_frame(key).unwrap();
            assert!(
                crate::frame_codec::is_single_zstd_frame(&stored),
                "frame {i} was not one tagged zstd frame"
            );
            assert_eq!(crate::frame_codec::load_frame(&stored).unwrap(), *span);
            assert_eq!(
                db.frame_hash(key).unwrap(),
                hash_frame_bytes(span.as_bytes())
            );
            assert!(!db.has_valid_cooked_soa(key).unwrap());
        }
    }

    #[test]
    fn grouped_frames_round_trip_and_migrate_does_not_wrap_again() {
        let one = std::fs::read_to_string(fixture("sulfolene.con")).unwrap();
        let mut text = String::new();
        for i in 0..80u32 {
            let shifted = one.replacen(
                "10.477713",
                &format!("{:.6}", 10.477713 + f64::from(i) * 1e-4),
                1,
            );
            text.push_str(&shifted);
            if !shifted.ends_with('\n') {
                text.push('\n');
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.con");
        std::fs::write(&path, &text).unwrap();
        let spans = raw_spans(&path);
        assert_eq!(spans.len(), 80);
        let db = ConCorpus::open(dir.path().join("db")).unwrap();
        let n = db.append_trajectory_str(1, &text, "mem").unwrap();
        assert_eq!(n, 80);
        let mut stored_sum = 0usize;
        let mut single_sum = 0usize;
        for (i, span) in spans.iter().enumerate() {
            let key = FrameKey {
                traj_id: 1,
                frame_idx: i as u32,
            };
            assert_eq!(db.get_frame_text(key).unwrap(), *span);
            assert_eq!(
                db.frame_hash(key).unwrap(),
                hash_frame_bytes(span.as_bytes())
            );
            let stored = db.stored_frame(key).unwrap();
            stored_sum += stored.len();
            single_sum += crate::frame_codec::store_frame(span, true).unwrap().len();
            if i == 0 {
                assert!(crate::frame_codec::is_group(&stored));
            } else if i < 64 {
                assert!(crate::frame_codec::is_redirect(&stored));
            }
            assert!(!db.has_valid_cooked_soa(key).unwrap());
        }
        assert!(stored_sum < single_sum, "{stored_sum} vs {single_sum}");
        assert_eq!(db.migrate_frames().unwrap(), 0);
        assert_eq!(
            db.get_frame_text(FrameKey {
                traj_id: 1,
                frame_idx: 79
            })
            .unwrap(),
            spans[79]
        );
    }

    #[test]
    fn legacy_utf8_reads_and_migrate_never_double_encodes() {
        let path = fixture("tiny_cuh2.con");
        let spans = raw_spans(&path);
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.set_compress_frames(false);
        let n = db.append_trajectory_path(1, &path).unwrap();
        assert_eq!(n as usize, spans.len());
        for (i, span) in spans.iter().enumerate() {
            let key = FrameKey {
                traj_id: 1,
                frame_idx: i as u32,
            };
            assert_eq!(db.stored_frame(key).unwrap(), span.as_bytes());
            assert_eq!(db.get_frame_text(key).unwrap(), *span);
            assert_eq!(
                db.frame_hash(key).unwrap(),
                hash_frame_bytes(span.as_bytes())
            );
        }
        drop(db);
        let db = ConCorpus::open(dir.path()).unwrap();
        let key0 = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        let hash0 = db.frame_hash(key0).unwrap();
        assert_eq!(db.migrate_frames().unwrap() as usize, spans.len());
        assert_eq!(db.get_frame_text(key0).unwrap(), spans[0]);
        assert_eq!(db.frame_hash(key0).unwrap(), hash0);
        let tagged = db.stored_frame(key0).unwrap();
        assert!(crate::frame_codec::is_single_zstd_frame(&tagged));
        assert_eq!(crate::frame_codec::load_frame(&tagged).unwrap(), spans[0]);
        assert!(std::str::from_utf8(&tagged).is_err());
        db.reindex().unwrap();
        assert_eq!(db.frame_hash(key0).unwrap(), hash0);
        assert_eq!(db.get_frame_text(key0).unwrap(), spans[0]);
        assert_eq!(db.migrate_frames().unwrap(), 0);
        assert_eq!(db.stored_frame(key0).unwrap(), tagged);
        assert!(!db.has_valid_cooked_soa(key0).unwrap());
    }

    #[test]
    fn repeated_ingest_stores_identical_frame_bytes() {
        let path = fixture("tiny_multi_cuh2.con");
        let mut dumps = Vec::new();
        for _ in 0..2 {
            let dir = tempfile::tempdir().unwrap();
            let db = ConCorpus::open(dir.path()).unwrap();
            db.append_trajectory_path(1, &path).unwrap();
            dumps.push(db.canonical_dump().unwrap());
        }
        assert_eq!(dumps[0], dumps[1]);
    }

    fn prepared_fixture(traj: u64, name: &str) -> (String, Vec<PreparedIndexPuts>) {
        let text = std::fs::read_to_string(fixture(name)).unwrap();
        let prepared = ConCorpus::prepare_trajectory_str(traj, &text, 0, true).unwrap();
        (text, prepared)
    }

    #[test]
    fn ingest_session_abort_drops_staged_frames_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let (_text, mut prepared) = prepared_fixture(7, "tiny_multi_cuh2.con");
        ConCorpus::group_prepared(&mut prepared).unwrap();
        let n = prepared.last().unwrap().fk.frame_idx + 1;
        {
            let mut session = IngestSession::begin(&db).unwrap();
            session.claim(7).unwrap();
            session.put_prepared(&prepared).unwrap();
            session.put_traj_meta(7, n, "partial.con".into()).unwrap();
        }
        assert!(db.traj_meta(7).unwrap().is_none());
        assert!(db.list_frame_keys().unwrap().is_empty());
        let fresh_dir = tempfile::tempdir().unwrap();
        let fresh = ConCorpus::open(fresh_dir.path()).unwrap();
        assert_eq!(
            db.canonical_dump().unwrap(),
            fresh.canonical_dump().unwrap()
        );
    }

    #[test]
    fn ingest_session_commit_matches_serial_and_blocks_a_second_claim() {
        let (text, mut prepared) = prepared_fixture(3, "tiny_multi_cuh2.con");
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        ConCorpus::group_prepared(&mut prepared).unwrap();
        let n = prepared.last().map(|p| p.fk.frame_idx + 1).unwrap_or(0);
        {
            let mut session = IngestSession::begin(&db).unwrap();
            session.claim(3).unwrap();
            session.put_prepared(&prepared).unwrap();
            session
                .put_traj_meta(3, n, "tiny_multi_cuh2.con".into())
                .unwrap();
            session.commit().unwrap();
        }
        let serial_dir = tempfile::tempdir().unwrap();
        let serial = ConCorpus::open(serial_dir.path()).unwrap();
        let n2 = serial
            .append_trajectory_str(3, &text, "tiny_multi_cuh2.con")
            .unwrap();
        assert_eq!(n, n2);
        assert_eq!(
            db.canonical_dump().unwrap(),
            serial.canonical_dump().unwrap()
        );
        let again = db.append_trajectory_str(3, &text, "again.con").unwrap_err();
        assert!(matches!(again, Error::TrajExists(3, _)), "{again}");
        let mut session = IngestSession::begin(&db).unwrap();
        let claimed = session.claim(3).unwrap_err();
        assert!(matches!(claimed, Error::TrajExists(3, _)), "{claimed}");
    }

    #[test]
    fn ingest_session_refuses_orphan_frames_without_overwriting_them() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let (_text, prepared) = prepared_fixture(1, "tiny_cuh2.con");
        db.with_write(prepared_bytes(&prepared), |wtxn| {
            for p in &prepared {
                db.put_index_puts(wtxn, p)?;
            }
            Ok(())
        })
        .unwrap();
        let before = db.list_frame_keys().unwrap();
        assert!(!before.is_empty());
        assert!(db.traj_meta(1).unwrap().is_none());
        let mut session = IngestSession::begin(&db).unwrap();
        let err = session.claim(1).unwrap_err();
        assert!(err.to_string().contains("no metadata"), "{err}");
        drop(session);
        assert!(db.traj_meta(1).unwrap().is_none());
        assert_eq!(db.list_frame_keys().unwrap(), before);
    }

    fn raw_span_one(text: &str) -> String {
        let mut it = ConFrameIterator::new(text);
        let (_frame, span) = it.next_with_raw_span(text).expect("frame").expect("parse");
        assert!(it.next().is_none(), "fixture is one frame");
        span.to_owned()
    }

    fn parsed_one(text: &str) -> ConFrame {
        let mut it = ConFrameIterator::new(text);
        it.next().expect("frame").expect("parse")
    }

    fn assert_same_numbers(stored: &ConFrame, source: &ConFrame) {
        assert_eq!(stored.header.boxl, source.header.boxl);
        assert_eq!(stored.header.angles, source.header.angles);
        assert_eq!(stored.header.masses_per_type, source.header.masses_per_type);
        assert_eq!(stored.atom_data.len(), source.atom_data.len());
        for i in 0..stored.atom_data.len() {
            assert_eq!(stored.xyz_at(i), source.xyz_at(i));
        }
    }

    /// Same generation when every source span hashes to that trajectory in order.
    /// A miss is what a resume treats as a new generation.
    fn resume_generation(db: &ConCorpus, text: &str) -> Option<TrajId> {
        let mut it = ConFrameIterator::new(text);
        let mut idx = 0u32;
        let mut traj = None;
        loop {
            let span = match it.next_with_raw_span(text) {
                None => break,
                Some(Err(_)) => return None,
                Some(Ok((_, span))) => span,
            };
            let hit = db
                .find_by_hash(hash_frame_bytes(span.as_bytes()))
                .unwrap()?;
            if hit.frame_idx != idx {
                return None;
            }
            match traj {
                None => traj = Some(hit.traj_id),
                Some(id) if id != hit.traj_id => return None,
                Some(_) => {}
            }
            idx += 1;
        }
        if idx == 0 {
            None
        } else {
            traj
        }
    }

    fn assert_extend_matches_append(db: &ConCorpus, head: &str, tail: &str) {
        let k0 = FrameKey {
            traj_id: 1,
            frame_idx: 0,
        };
        let k1 = FrameKey {
            traj_id: 1,
            frame_idx: 1,
        };
        let head_span = raw_span_one(head);
        let tail_span = raw_span_one(tail);
        assert_eq!(db.get_frame_text(k0).unwrap(), head_span);
        assert_eq!(db.get_frame_text(k1).unwrap(), tail_span);
        assert!(tail_span.contains("9.87654321098765"), "{tail_span}");
        assert!(tail_span.contains("1000000.987654321"), "{tail_span}");
        assert!(tail_span.contains("0.00000000987654321"), "{tail_span}");
        assert!(head_span.contains("1.23456789012345"));
        assert!(head_span.contains("1000000.123456789"));
        assert!(head_span.contains("0.00000000123456789"));
        assert!(head_span.contains("15.345600123456789"));
        assert_same_numbers(&db.get_frame(k1).unwrap(), &parsed_one(tail));
        assert_same_numbers(&db.get_frame(k0).unwrap(), &parsed_one(head));
        assert_eq!(
            db.frame_hash(k1).unwrap(),
            hash_frame_bytes(tail_span.as_bytes())
        );
        let file = format!("{head}{tail}");
        assert_eq!(resume_generation(db, &file), Some(1));
        assert_eq!(db.traj_meta(1).unwrap().unwrap().n_frames, 2);
        let whole = tempfile::tempdir().unwrap();
        let appended = ConCorpus::open(whole.path()).unwrap();
        appended.append_trajectory_str(1, &file, "run.con").unwrap();
        for idx in 0..2 {
            let key = FrameKey {
                traj_id: 1,
                frame_idx: idx,
            };
            assert_eq!(
                db.get_frame_text(key).unwrap(),
                appended.get_frame_text(key).unwrap()
            );
            assert_eq!(
                db.frame_hash(key).unwrap(),
                appended.frame_hash(key).unwrap()
            );
        }
    }

    fn reopen_matches_append(dir: &std::path::Path, head: &str, tail: &str) {
        let db = ConCorpus::open(dir).unwrap();
        assert_extend_matches_append(&db, head, tail);
    }

    #[test]
    fn extend_trajectory_str_keeps_source_text_and_generation() {
        let head = std::fs::read_to_string(fixture("highprec_a.con")).unwrap();
        let tail = std::fs::read_to_string(fixture("highprec_b.con")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        {
            let db = ConCorpus::open(dir.path()).unwrap();
            assert_eq!(db.append_trajectory_str(1, &head, "run.con").unwrap(), 1);
            assert_eq!(db.extend_trajectory_str(1, &tail, "run.con").unwrap(), 2);
            assert_extend_matches_append(&db, &head, &tail);
        }
        reopen_matches_append(dir.path(), &head, &tail);
    }

    #[test]
    fn extend_trajectory_path_keeps_source_text_and_generation() {
        let head = std::fs::read_to_string(fixture("highprec_a.con")).unwrap();
        let tail = std::fs::read_to_string(fixture("highprec_b.con")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        assert_eq!(
            db.append_trajectory_path(1, fixture("highprec_a.con"))
                .unwrap(),
            1
        );
        assert_eq!(
            db.extend_trajectory_path(1, fixture("highprec_b.con"))
                .unwrap(),
            2
        );
        assert_extend_matches_append(&db, &head, &tail);
        let path = dir.path().to_path_buf();
        drop(db);
        reopen_matches_append(&path, &head, &tail);
    }

    #[test]
    fn hash_con_text_matches_stored_hash_of_high_precision_file() {
        let head = std::fs::read_to_string(fixture("highprec_a.con")).unwrap();
        let tail = std::fs::read_to_string(fixture("highprec_b.con")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_path(1, fixture("highprec_a.con"))
            .unwrap();
        db.extend_trajectory_path(1, fixture("highprec_b.con"))
            .unwrap();
        db.append_trajectory_str(2, &format!("{tail}{head}"), "pair.con")
            .unwrap();
        let key = |traj_id, frame_idx| FrameKey { traj_id, frame_idx };
        let h_head = ConCorpus::hash_con_text(&head).unwrap();
        let h_tail = ConCorpus::hash_con_text(&tail).unwrap();
        assert_eq!(h_head, db.frame_hash(key(1, 0)).unwrap());
        assert_eq!(h_tail, db.frame_hash(key(1, 1)).unwrap());
        assert_eq!(h_tail, db.frame_hash(key(2, 0)).unwrap());
        assert_eq!(h_head, db.frame_hash(key(2, 1)).unwrap());
        assert_eq!(db.find_by_hash(h_head).unwrap(), Some(key(1, 0)));
        assert_eq!(db.find_by_hash(h_tail).unwrap(), Some(key(1, 1)));
        assert_eq!(
            ConCorpus::hash_con_text(&format!("{head}{tail}")).unwrap(),
            h_head
        );
        assert!(ConCorpus::hash_con_text("").is_err());
    }

    #[test]
    fn in_memory_frames_are_written_round_trip() {
        let head = std::fs::read_to_string(fixture("highprec_a.con")).unwrap();
        let tail = std::fs::read_to_string(fixture("highprec_b.con")).unwrap();
        let frames = [parsed_one(&head), parsed_one(&tail)];
        let round_trip = |frame: &ConFrame| {
            let mut buf = Cursor::new(Vec::new());
            {
                let mut w = ConFrameWriter::with_float_format(&mut buf, FloatFormat::RoundTrip);
                w.write_frame(frame).unwrap();
            }
            String::from_utf8(buf.into_inner()).unwrap()
        };
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_frames(1, &frames[..1], "memory")
            .unwrap();
        db.extend_trajectory_frames(1, &frames[1..], "memory")
            .unwrap();
        for (idx, frame) in (0u32..).zip(frames.iter()) {
            let key = FrameKey {
                traj_id: 1,
                frame_idx: idx,
            };
            let stored = db.get_frame_text(key).unwrap();
            assert_eq!(stored, round_trip(frame));
            assert_same_numbers(&db.get_frame(key).unwrap(), frame);
            assert_eq!(
                db.frame_hash(key).unwrap(),
                ConCorpus::hash_con_text(&stored).unwrap()
            );
        }
        let stored = db
            .get_frame_text(FrameKey {
                traj_id: 1,
                frame_idx: 0,
            })
            .unwrap();
        assert!(stored.contains("21.702000987654323"), "{stored}");
        assert!(stored.contains("1.23456789e-9"), "{stored}");
    }

    #[test]
    fn legacy_six_decimal_frames_stay_a_separate_generation() {
        let original = std::fs::read_to_string(fixture("highprec_a.con")).unwrap();
        let parsed = parsed_one(&original);
        let mut buf = Cursor::new(Vec::new());
        {
            let mut w = ConFrameWriter::with_float_format(&mut buf, FloatFormat::DecimalPlaces(6));
            w.write_frame(&parsed).unwrap();
        }
        let legacy = String::from_utf8(buf.into_inner()).unwrap();
        assert_ne!(legacy, original);
        assert!(!legacy.contains("1.23456789012345"), "{legacy}");
        assert!(!legacy.contains("0.00000000123456789"), "{legacy}");
        assert!(!legacy.contains("1000000.123456789"), "{legacy}");
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        db.append_trajectory_frames_with_precision(4, &[parsed], "old-extend", 6)
            .unwrap();
        let key = FrameKey {
            traj_id: 4,
            frame_idx: 0,
        };
        let stored = db.get_frame_text(key).unwrap();
        assert_eq!(stored, legacy);
        let path = dir.path().to_path_buf();
        drop(db);
        let db = ConCorpus::open(&path).unwrap();
        assert_eq!(db.get_frame_text(key).unwrap(), stored);
        assert_eq!(
            db.find_by_hash(hash_frame_bytes(stored.as_bytes()))
                .unwrap(),
            Some(key)
        );
        assert_eq!(
            db.find_by_hash(hash_frame_bytes(original.as_bytes()))
                .unwrap(),
            None
        );
        assert_eq!(resume_generation(&db, &original), None);
        match resume_generation(&db, &stored) {
            Some(4) => {}
            None => assert!(db.get_frame(key).is_err()),
            other => panic!("stored spelling resumed as {other:?}"),
        }
        let more = std::fs::read_to_string(fixture("highprec_b.con")).unwrap();
        assert_eq!(db.extend_trajectory_str(4, &more, "more").unwrap(), 2);
        assert_eq!(db.get_frame_text(key).unwrap(), stored);
        assert_eq!(
            db.get_frame_text(FrameKey {
                traj_id: 4,
                frame_idx: 1,
            })
            .unwrap(),
            more
        );
        let reread = db.get_frame(key);
        match reread {
            Ok(frame) => {
                assert_ne!(frame.x_at(0), parsed_one(&original).x_at(0));
                assert_ne!(
                    frame.header.masses_per_type,
                    parsed_one(&original).header.masses_per_type
                );
                assert_ne!(frame.header.boxl, parsed_one(&original).header.boxl);
            }
            Err(err) => {
                let msg = err.to_string();
                assert!(
                    msg.contains("positive") || msg.contains("parse") || msg.contains("Parse"),
                    "{msg}"
                );
            }
        }
    }

    #[test]
    fn con_spec_v4_ingest_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let db = ConCorpus::open(dir.path()).unwrap();
        let src = std::fs::read_to_string(fixture("tiny_cuh2.convel")).unwrap();
        let mut lines: Vec<&str> = src.lines().collect();
        let v4_meta = r#"{"con_spec_version":4,"time":25.0,"timestep":0.5,"sections":["velocities"],"units":{"length":"angstrom","energy":"eV","mass":"amu","time":"ps"}}"#;
        lines[1] = v4_meta;
        let v4_text = format!("{}\n", lines.join("\n"));

        assert_eq!(db.append_trajectory_str(77, &v4_text, "v4-rt").unwrap(), 1);
        let key = FrameKey {
            traj_id: 77,
            frame_idx: 0,
        };
        assert_eq!(db.get_frame_text(key).unwrap(), v4_text);
        let frame = db.get_frame(key).unwrap();
        assert_eq!(frame.header.spec_version, 4);
        assert_eq!(frame.header.time(), Some(25.0));
        assert_eq!(frame.header.timestep(), Some(0.5));
        assert!(frame.has_velocities());
    }

    #[test]
    fn rejects_dcache_and_pnfs_paths_without_creating_dir() {
        for bad in [
            "/dcache/proj/campaign/corpus",
            "/pnfs/grid.sara.nl/data/proj/corpus",
            "/dcache",
            "/pnfs",
        ] {
            let err = ConCorpus::open(bad)
                .err()
                .expect("expected ConCorpus::open to refuse remote path")
                .to_string();
            assert!(
                err.contains("refusing live LMDB ingest"),
                "expected remote refusal for {bad}, got: {err}"
            );
            let err_shard = crate::ShardedConCorpus::open(bad, 4)
                .err()
                .expect("expected ShardedConCorpus::open to refuse remote path")
                .to_string();
            assert!(
                err_shard.contains("refusing live LMDB ingest"),
                "expected shard remote refusal for {bad}, got: {err_shard}"
            );
        }
    }

    #[test]
    fn local_paths_named_like_dcache_substrings_remain_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let ok_path = dir.path().join("dcache_staging_local").join("pnfs_copy");
        reject_remote_lmdb_path(&ok_path).unwrap();
        let _db = ConCorpus::open(&ok_path).unwrap();
    }

    #[test]
    fn mountinfo_parser_detects_remote_lmdb_mounts_by_longest_prefix() {
        let sample = "\
22 1 8:1 / / rw,relatime - ext4 /dev/sda1 rw
55 22 0:42 / /mnt/remote rw,relatime - nfs4 server:/export rw
56 22 0:43 / /mnt/remote/local_scratch rw,relatime - xfs /dev/nvme0n1 rw
57 22 0:44 / /mnt/webdav\\040store rw,relatime - fuse.davfs https://webdav.example/ rw
";
        let (mp, fs) =
            mountinfo_fstype_for_path(sample, Path::new("/mnt/remote/campaign/db")).unwrap();
        assert_eq!(mp, "/mnt/remote");
        assert_eq!(fs, "nfs4");
        assert!(is_disallowed_remote_fstype(&fs));

        let (mp_local, fs_local) =
            mountinfo_fstype_for_path(sample, Path::new("/mnt/remote/local_scratch/db")).unwrap();
        assert_eq!(mp_local, "/mnt/remote/local_scratch");
        assert_eq!(fs_local, "xfs");
        assert!(!is_disallowed_remote_fstype(&fs_local));

        let (mp_dav, fs_dav) =
            mountinfo_fstype_for_path(sample, Path::new("/mnt/webdav store/corpus")).unwrap();
        assert_eq!(mp_dav, "/mnt/webdav store");
        assert_eq!(fs_dav, "fuse.davfs");
        assert!(is_disallowed_remote_fstype(&fs_dav));
    }
}
