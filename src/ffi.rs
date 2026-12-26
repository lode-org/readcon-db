//! C ABI for readcon-db (always linked into cdylib/staticlib).
//!
//! Status codes mirror a small subset of readcon-core style (negative = error).

use std::ffi::CStr;
use std::os::raw::{c_char, c_int};
use std::ptr;
use std::sync::{Arc, Mutex};

use crate::corpus::ConCorpus;
use crate::keys::{hash_frame_bytes, FrameKey};
use crate::select::Select;

/// The call succeeded.
pub const RKRDB_OK: c_int = 0;
/// The call failed. `rkrdb_last_error` holds the message.
pub const RKRDB_ERR: c_int = -1;
/// The frame or key is not in the corpus.
pub const RKRDB_NOT_FOUND: c_int = -2;
/// A pointer argument was null, or the handle is not open.
pub const RKRDB_NULL: c_int = -3;

/// Breaking-change major for the public C ABI.
pub const RKRDB_ABI_VERSION_MAJOR: u32 = 1;
/// Additive-change minor for the public C ABI.
pub const RKRDB_ABI_VERSION_MINOR: u32 = 4;
/// Layout revision for exported records and the handle contract.
pub const RKRDB_ABI_LAYOUT_REVISION: u32 = 1;

/// Returns the breaking-change major of the loaded library's C ABI.
#[no_mangle]
pub extern "C" fn rkrdb_abi_version_major() -> u32 {
    RKRDB_ABI_VERSION_MAJOR
}

/// Returns the additive-change minor of the loaded library's C ABI.
#[no_mangle]
pub extern "C" fn rkrdb_abi_version_minor() -> u32 {
    RKRDB_ABI_VERSION_MINOR
}

/// Returns the layout revision of the loaded library's C ABI.
#[no_mangle]
pub extern "C" fn rkrdb_abi_layout_revision() -> u32 {
    RKRDB_ABI_LAYOUT_REVISION
}

/// Returns the stable human-readable ABI negotiation stamp.
///
/// The pointer refers to static storage and must not be freed.
#[no_mangle]
pub extern "C" fn rkrdb_abi_stamp() -> *const c_char {
    const STAMP: &[u8] = b"readcon-db/abi-1.4/layout-1\0";
    STAMP.as_ptr() as *const c_char
}

/// Whether a library with stamp `library` serves a caller built against
/// `caller`: equal major, equal layout revision, library minor at least the
/// caller's. Each triple is `(major, minor, layout_revision)`.
const fn abi_accepts(library: (u32, u32, u32), caller: (u32, u32, u32)) -> bool {
    caller.0 == library.0 && caller.2 == library.2 && caller.1 <= library.1
}

/// Returns 1 when the loaded library can serve a caller built against the
/// given `RKRDB_ABI_VERSION_MAJOR`, `RKRDB_ABI_VERSION_MINOR` and
/// `RKRDB_ABI_LAYOUT_REVISION`, and 0 otherwise.
#[no_mangle]
pub extern "C" fn rkrdb_abi_compatible(major: u32, minor: u32, layout_revision: u32) -> c_int {
    c_int::from(abi_accepts(
        (
            RKRDB_ABI_VERSION_MAJOR,
            RKRDB_ABI_VERSION_MINOR,
            RKRDB_ABI_LAYOUT_REVISION,
        ),
        (major, minor, layout_revision),
    ))
}

struct Handle {
    /// Shared so ingest runs **outside** the handle-table mutex (no app-level writer serialize).
    corpus: Arc<ConCorpus>,
    last_keys: Vec<FrameKey>,
    last_error: String,
    /// Passed to `velocity_file_time_unit`. Empty means no override.
    velocity_time_unit: Option<String>,
}

static HANDLES: Mutex<Vec<Option<Box<Handle>>>> = Mutex::new(Vec::new());

fn push_handle(h: Handle) -> Result<usize, c_int> {
    let mut g = HANDLES.lock().map_err(|_| RKRDB_ERR)?;
    for (i, slot) in g.iter_mut().enumerate() {
        if slot.is_none() {
            *slot = Some(Box::new(h));
            return Ok(i);
        }
    }
    g.push(Some(Box::new(h)));
    Ok(g.len() - 1)
}

/// Brief table lock for bookkeeping only — not held across ingest/select CPU or LMDB work.
fn with_handle<F, T>(id: usize, f: F) -> Result<T, c_int>
where
    F: FnOnce(&mut Handle) -> Result<T, c_int>,
{
    let mut g = HANDLES.lock().map_err(|_| RKRDB_ERR)?;
    let slot = g.get_mut(id).ok_or(RKRDB_NULL)?;
    let h = slot.as_mut().ok_or(RKRDB_NULL)?;
    f(h)
}

fn corpus_arc(id: usize) -> Result<Arc<ConCorpus>, c_int> {
    let g = HANDLES.lock().map_err(|_| RKRDB_ERR)?;
    let slot = g.get(id).ok_or(RKRDB_NULL)?;
    let h = slot.as_ref().ok_or(RKRDB_NULL)?;
    Ok(Arc::clone(&h.corpus))
}

fn set_err_id(id: usize, e: impl ToString) {
    if let Ok(mut g) = HANDLES.lock() {
        if let Some(Some(h)) = g.get_mut(id) {
            h.last_error = e.to_string();
        }
    }
}

fn set_err(h: &mut Handle, e: impl ToString) {
    h.last_error = e.to_string();
}

/// Open corpus directory. On success writes opaque handle id to `out_id` (>=0).
/// Returns RKRDB_OK or error code.
///
/// # Safety
///
/// `path` must be null or point to a NUL-terminated string valid for this call,
/// and `out_id` must be null or point to writable storage for a `usize`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_open(path: *const c_char, out_id: *mut usize) -> c_int {
    if path.is_null() || out_id.is_null() {
        return RKRDB_NULL;
    }
    let cpath = unsafe { CStr::from_ptr(path) };
    let path = match cpath.to_str() {
        Ok(s) => s,
        Err(_) => return RKRDB_ERR,
    };
    match ConCorpus::open(path) {
        Ok(corpus) => match push_handle(Handle {
            corpus: Arc::new(corpus),
            last_keys: Vec::new(),
            last_error: String::new(),
            velocity_time_unit: None,
        }) {
            Ok(id) => {
                unsafe { *out_id = id };
                RKRDB_OK
            }
            Err(code) => code,
        },
        Err(_) => RKRDB_ERR,
    }
}

/// Open an existing corpus `MDB_RDONLY`. No mkdir, no write txn.
///
/// # Safety
///
/// `path` must be null or point to a NUL-terminated string valid for this call,
/// and `out_id` must be null or point to writable storage for a `usize`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_open_readonly(path: *const c_char, out_id: *mut usize) -> c_int {
    if path.is_null() || out_id.is_null() {
        return RKRDB_NULL;
    }
    let cpath = unsafe { CStr::from_ptr(path) };
    let path = match cpath.to_str() {
        Ok(s) => s,
        Err(_) => return RKRDB_ERR,
    };
    match ConCorpus::open_readonly(path) {
        Ok(corpus) => match push_handle(Handle {
            corpus: Arc::new(corpus),
            last_keys: Vec::new(),
            last_error: String::new(),
            velocity_time_unit: None,
        }) {
            Ok(id) => {
                unsafe { *out_id = id };
                RKRDB_OK
            }
            Err(code) => code,
        },
        Err(_) => RKRDB_ERR,
    }
}

/// Pack one frame as RCSO bytes for `MPI_Bcast` on the *caller* communicator.
/// `buf == NULL` returns the required size. Rank 0 of that comm calls this;
/// other ranks never open the env.
///
/// # Safety
///
/// When non-null, `buf` must point to at least `buflen` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_pack_frame(
    id: usize,
    traj_id: u64,
    frame_idx: u32,
    buf: *mut u8,
    buflen: usize,
) -> c_int {
    let key = FrameKey { traj_id, frame_idx };
    with_handle(id, |h| match h.corpus.pack_frame(key) {
        Ok(bytes) => {
            if buf.is_null() {
                return Ok(bytes.len() as c_int);
            }
            if bytes.len() > buflen {
                set_err(h, "buffer too small");
                return Ok(RKRDB_ERR);
            }
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len());
            }
            Ok(bytes.len() as c_int)
        }
        Err(e) => {
            set_err(h, e);
            Ok(RKRDB_ERR)
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Pack many frames as one RCSB envelope. `buf == NULL` returns the required size.
/// Rank 0 of the caller comm packs; others never open the env.
///
/// # Safety
///
/// When non-null, `traj_ids` and `frame_idxs` must each point to `nkeys`
/// readable elements, and `buf` (when non-null) must point to `buflen` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_pack_frames(
    id: usize,
    traj_ids: *const u64,
    frame_idxs: *const u32,
    nkeys: u32,
    buf: *mut u8,
    buflen: usize,
) -> c_int {
    if traj_ids.is_null() || frame_idxs.is_null() || nkeys == 0 {
        return RKRDB_NULL;
    }
    let n = nkeys as usize;
    let trajs = unsafe { std::slice::from_raw_parts(traj_ids, n) };
    let frames = unsafe { std::slice::from_raw_parts(frame_idxs, n) };
    let keys: Vec<FrameKey> = trajs
        .iter()
        .zip(frames.iter())
        .map(|(&traj_id, &frame_idx)| FrameKey { traj_id, frame_idx })
        .collect();
    with_handle(id, |h| match h.corpus.pack_frames(&keys) {
        Ok(bytes) => {
            if buf.is_null() {
                return Ok(bytes.len() as c_int);
            }
            if bytes.len() > buflen {
                set_err(h, "buffer too small");
                return Ok(RKRDB_ERR);
            }
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len());
            }
            Ok(bytes.len() as c_int)
        }
        Err(e) => {
            set_err(h, e);
            Ok(RKRDB_ERR)
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Number of RCSO blobs in an RCSB envelope. No corpus handle.
///
/// # Safety
///
/// When non-null, `buf` must point to `buflen` readable bytes and `out_n` must
/// point to writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_unpack_batch_nframes(
    buf: *const u8,
    buflen: usize,
    out_n: *mut u32,
) -> c_int {
    if buf.is_null() || out_n.is_null() {
        return RKRDB_NULL;
    }
    let slice = unsafe { std::slice::from_raw_parts(buf, buflen) };
    match crate::cooked_soa::decode_batch(slice) {
        Ok(parts) => {
            unsafe { *out_n = parts.len() as u32 };
            RKRDB_OK
        }
        Err(_) => RKRDB_ERR,
    }
}

/// Unpack one RCSO item from an RCSB envelope into xyz. No corpus handle.
///
/// # Safety
///
/// When non-null, `buf` must point to `buflen` readable bytes, `out_xyz` must
/// point to `3 * capacity_atoms` writable `f64` values, and `out_natoms` must
/// point to writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_unpack_batch_item(
    buf: *const u8,
    buflen: usize,
    index: u32,
    out_xyz: *mut f64,
    capacity_atoms: u32,
    out_natoms: *mut u32,
) -> c_int {
    if buf.is_null() || out_xyz.is_null() || out_natoms.is_null() {
        return RKRDB_NULL;
    }
    let slice = unsafe { std::slice::from_raw_parts(buf, buflen) };
    let parts = match crate::cooked_soa::decode_batch(slice) {
        Ok(p) => p,
        Err(_) => return RKRDB_ERR,
    };
    let item = match parts.get(index as usize) {
        Some(b) => b,
        None => return RKRDB_NOT_FOUND,
    };
    rkrdb_unpack_positions(
        item.as_ptr(),
        item.len(),
        out_xyz,
        capacity_atoms,
        out_natoms,
    )
}

/// Unpack RCSO positions (no corpus handle — MPI worker side).
///
/// # Safety
///
/// When non-null, `buf` must point to `buflen` readable bytes, `out_xyz` must
/// point to `3 * capacity_atoms` writable `f64` values, and `out_natoms` must
/// point to writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_unpack_positions(
    buf: *const u8,
    buflen: usize,
    out_xyz: *mut f64,
    capacity_atoms: u32,
    out_natoms: *mut u32,
) -> c_int {
    if buf.is_null() || out_xyz.is_null() || out_natoms.is_null() {
        return RKRDB_NULL;
    }
    let slice = unsafe { std::slice::from_raw_parts(buf, buflen) };
    let cooked = match crate::cooked_soa::CookedSoa::decode(slice) {
        Ok(c) => c,
        Err(_) => return RKRDB_ERR,
    };
    if cooked.natoms > capacity_atoms {
        return RKRDB_ERR;
    }
    unsafe { *out_natoms = cooked.natoms };
    let n = cooked.natoms as usize;
    let dest = unsafe { std::slice::from_raw_parts_mut(out_xyz, n.saturating_mul(3)) };
    for (i, p) in cooked.positions.iter().enumerate() {
        dest[i * 3] = p[0];
        dest[i * 3 + 1] = p[1];
        dest[i * 3 + 2] = p[2];
    }
    RKRDB_OK
}

/// Drop the corpus handle. The id must not be used again.
///
/// # Safety
///
/// `id` must not be used by any other thread after closing.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_close(id: usize) -> c_int {
    let Ok(mut g) = HANDLES.lock() else {
        return RKRDB_ERR;
    };
    if let Some(slot) = g.get_mut(id) {
        *slot = None;
        RKRDB_OK
    } else {
        RKRDB_NULL
    }
}

/// Last error message (thread-safe snapshot into caller buffer). Returns bytes written excluding NUL,
/// or -1 if truncated / null.
///
/// # Safety
///
/// When non-null, `buf` must point to at least `buflen` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_last_error(id: usize, buf: *mut c_char, buflen: usize) -> c_int {
    if buf.is_null() || buflen == 0 {
        return RKRDB_NULL;
    }
    with_handle(id, |h| {
        let bytes = h.last_error.as_bytes();
        let n = (buflen - 1).min(bytes.len());
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), buf as *mut u8, n);
            *buf.add(n) = 0;
        }
        Ok(n as c_int)
    })
    .unwrap_or(RKRDB_NULL)
}

fn parse_units_json(p: *const c_char) -> Result<Option<serde_json::Value>, c_int> {
    if p.is_null() {
        return Ok(None);
    }
    let s = unsafe { CStr::from_ptr(p) }
        .to_str()
        .map_err(|_| RKRDB_ERR)?;
    if s.is_empty() {
        return Ok(None);
    }
    serde_json::from_str(s).map(Some).map_err(|_| RKRDB_ERR)
}

/// `units_json` is optional JSON (`{"length":"A","energy":"ev"}`). NULL stamps nothing.
///
/// # Safety
///
/// `path` and `units_json` must be null or point to NUL-terminated strings valid
/// for this call, and `out_n_frames` must be null or writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_append_trajectory_units(
    id: usize,
    traj_id: u64,
    path: *const c_char,
    units_json: *const c_char,
    out_n_frames: *mut u32,
) -> c_int {
    if path.is_null() {
        return RKRDB_NULL;
    }
    let cpath = unsafe { CStr::from_ptr(path) };
    let path = match cpath.to_str() {
        Ok(s) => s,
        Err(_) => return RKRDB_ERR,
    };
    let units = match parse_units_json(units_json) {
        Ok(u) => u,
        Err(c) => return c,
    };
    let corpus = match corpus_arc(id) {
        Ok(c) => c,
        Err(c) => return c,
    };
    match corpus.append_trajectory_path_units(traj_id, path, units) {
        Ok(n) => {
            if !out_n_frames.is_null() {
                unsafe { *out_n_frames = n };
            }
            RKRDB_OK
        }
        Err(e) => {
            set_err_id(id, e);
            RKRDB_ERR
        }
    }
}

/// Ingest a UTF-8 CON path as a new trajectory. Writes the committed frame count to `out_nframes`.
///
/// # Safety
///
/// `path` must be null or point to a NUL-terminated string valid for this call,
/// and `out_n_frames` must be null or writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_append_trajectory(
    id: usize,
    traj_id: u64,
    path: *const c_char,
    out_n_frames: *mut u32,
) -> c_int {
    rkrdb_append_trajectory_units(id, traj_id, path, ptr::null(), out_n_frames)
}

/// Ingest CON text. `source` may be NULL (`"memory"`).
///
/// # Safety
///
/// `text` and `source` must be null or point to NUL-terminated strings valid for
/// this call, and `out_n_frames` must be null or writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_append_trajectory_str(
    id: usize,
    traj_id: u64,
    text: *const c_char,
    source: *const c_char,
    out_n_frames: *mut u32,
) -> c_int {
    if text.is_null() {
        return RKRDB_NULL;
    }
    let text = match unsafe { CStr::from_ptr(text) }.to_str() {
        Ok(s) => s,
        Err(_) => return RKRDB_ERR,
    };
    let source = if source.is_null() {
        "memory"
    } else {
        match unsafe { CStr::from_ptr(source) }.to_str() {
            Ok(s) if !s.is_empty() => s,
            Ok(_) => "memory",
            Err(_) => return RKRDB_ERR,
        }
    };
    let corpus = match corpus_arc(id) {
        Ok(c) => c,
        Err(c) => return c,
    };
    match corpus.append_trajectory_str(traj_id, text, source) {
        Ok(n) => {
            if !out_n_frames.is_null() {
                unsafe { *out_n_frames = n };
            }
            RKRDB_OK
        }
        Err(e) => {
            set_err_id(id, e);
            RKRDB_ERR
        }
    }
}

/// Append CON text after the live frame count. `source` may be NULL (`"memory"`).
/// A span that does not parse writes nothing.
///
/// # Safety
///
/// `text` and `source` must be null or point to NUL-terminated strings valid for
/// this call, and `out_n_frames` must be null or writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_extend_trajectory_str(
    id: usize,
    traj_id: u64,
    text: *const c_char,
    source: *const c_char,
    out_n_frames: *mut u32,
) -> c_int {
    if text.is_null() {
        return RKRDB_NULL;
    }
    let text = match unsafe { CStr::from_ptr(text) }.to_str() {
        Ok(s) => s,
        Err(_) => return RKRDB_ERR,
    };
    let source = if source.is_null() {
        "memory"
    } else {
        match unsafe { CStr::from_ptr(source) }.to_str() {
            Ok(s) if !s.is_empty() => s,
            Ok(_) => "memory",
            Err(_) => return RKRDB_ERR,
        }
    };
    let corpus = match corpus_arc(id) {
        Ok(c) => c,
        Err(c) => return c,
    };
    match corpus.extend_trajectory_str(traj_id, text, source) {
        Ok(n) => {
            if !out_n_frames.is_null() {
                unsafe { *out_n_frames = n };
            }
            RKRDB_OK
        }
        Err(e) => {
            set_err_id(id, e);
            RKRDB_ERR
        }
    }
}

/// Ingest one parsed `RKRConFrame*` from libreadcon_core. Caller keeps the handle.
///
/// # Safety
///
/// When non-null, `frame` must point to a valid `readcon_core::types::ConFrame`
/// for this call, `source` must be null or a NUL-terminated string, and
/// `out_n_frames` must be null or writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_append_trajectory_frame(
    id: usize,
    traj_id: u64,
    frame: *const std::ffi::c_void,
    source: *const c_char,
    out_n_frames: *mut u32,
) -> c_int {
    ingest_trajectory_frame(id, traj_id, frame, source, out_n_frames, false)
}

/// Extend an existing trajectory with one parsed frame, or create it.
/// Returns the total frame count. Caller retains ownership of the frame.
///
/// # Safety
///
/// When non-null, `frame` must point to a valid `readcon_core::types::ConFrame`
/// for this call, `source` must be null or a NUL-terminated string, and
/// `out_n_frames` must be null or writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_extend_trajectory_frame(
    id: usize,
    traj_id: u64,
    frame: *const std::ffi::c_void,
    source: *const c_char,
    out_n_frames: *mut u32,
) -> c_int {
    ingest_trajectory_frame(id, traj_id, frame, source, out_n_frames, true)
}

unsafe fn ingest_trajectory_frame(
    id: usize,
    traj_id: u64,
    frame: *const std::ffi::c_void,
    source: *const c_char,
    out_n_frames: *mut u32,
    extend: bool,
) -> c_int {
    if frame.is_null() {
        return RKRDB_NULL;
    }
    let source = if source.is_null() {
        "memory"
    } else {
        match unsafe { CStr::from_ptr(source) }.to_str() {
            Ok(s) if !s.is_empty() => s,
            Ok(_) => "memory",
            Err(_) => return RKRDB_ERR,
        }
    };
    let corpus = match corpus_arc(id) {
        Ok(c) => c,
        Err(c) => return c,
    };
    let parsed = unsafe { &*(frame as *const readcon_core::types::ConFrame) };
    let frames = std::slice::from_ref(parsed);
    let result = if extend {
        corpus.extend_trajectory_frames(traj_id, frames, source)
    } else {
        corpus.append_trajectory_frames(traj_id, frames, source)
    };
    match result {
        Ok(n) => {
            if !out_n_frames.is_null() {
                unsafe { *out_n_frames = n };
            }
            RKRDB_OK
        }
        Err(e) => {
            set_err_id(id, e);
            RKRDB_ERR
        }
    }
}

/// Create the trajectory or append frames after the live count.
/// `units_json` is optional; NULL stamps nothing on the new frames.
///
/// # Safety
///
/// `path` and `units_json` must be null or point to NUL-terminated strings valid
/// for this call, and `out_n_frames` must be null or writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_extend_trajectory_units(
    id: usize,
    traj_id: u64,
    path: *const c_char,
    units_json: *const c_char,
    out_n_frames: *mut u32,
) -> c_int {
    if path.is_null() {
        return RKRDB_NULL;
    }
    let cpath = unsafe { CStr::from_ptr(path) };
    let path = match cpath.to_str() {
        Ok(s) => s,
        Err(_) => return RKRDB_ERR,
    };
    let units = match parse_units_json(units_json) {
        Ok(u) => u,
        Err(c) => return c,
    };
    let corpus = match corpus_arc(id) {
        Ok(c) => c,
        Err(c) => return c,
    };
    match corpus.extend_trajectory_path_units(traj_id, path, units) {
        Ok(n) => {
            if !out_n_frames.is_null() {
                unsafe { *out_n_frames = n };
            }
            RKRDB_OK
        }
        Err(e) => {
            set_err_id(id, e);
            RKRDB_ERR
        }
    }
}

/// Append a UTF-8 CON path to an existing trajectory, or create it when it is absent.
///
/// # Safety
///
/// `path` must be null or point to a NUL-terminated string valid for this call,
/// and `out_n_frames` must be null or writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_extend_trajectory(
    id: usize,
    traj_id: u64,
    path: *const c_char,
    out_n_frames: *mut u32,
) -> c_int {
    rkrdb_extend_trajectory_units(id, traj_id, path, ptr::null(), out_n_frames)
}

/// Convert stored numbers and rewrite CON `units` for every frame of `traj_id`.
///
/// # Safety
///
/// `units_json` must be null or point to a NUL-terminated string valid for this
/// call, and `out_n_frames` must be null or writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_set_units(
    id: usize,
    traj_id: u64,
    units_json: *const c_char,
    out_n_frames: *mut u32,
) -> c_int {
    if units_json.is_null() {
        return RKRDB_NULL;
    }
    let units = match parse_units_json(units_json) {
        Ok(Some(u)) => u,
        Ok(None) => return RKRDB_ERR,
        Err(c) => return c,
    };
    let corpus = match corpus_arc(id) {
        Ok(c) => c,
        Err(c) => return c,
    };
    match corpus.set_trajectory_units(traj_id, units) {
        Ok(n) => {
            if !out_n_frames.is_null() {
                unsafe { *out_n_frames = n };
            }
            RKRDB_OK
        }
        Err(e) => {
            set_err_id(id, e);
            RKRDB_ERR
        }
    }
}

/// Replace the caller-defined metadata object of `traj_id` with
/// `metadata_json` (a JSON object). `RKRDB_NOT_FOUND` when the trajectory
/// does not exist. Added in ABI 1.4.
///
/// # Safety
///
/// `metadata_json` must be null or point to a NUL-terminated string valid for
/// this call.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_set_trajectory_metadata(
    id: usize,
    traj_id: u64,
    metadata_json: *const c_char,
) -> c_int {
    if metadata_json.is_null() {
        return RKRDB_NULL;
    }
    let text = match unsafe { CStr::from_ptr(metadata_json) }.to_str() {
        Ok(t) => t,
        Err(_) => return RKRDB_ERR,
    };
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            set_err_id(id, format!("trajectory metadata is not JSON: {e}"));
            return RKRDB_ERR;
        }
    };
    let corpus = match corpus_arc(id) {
        Ok(c) => c,
        Err(c) => return c,
    };
    match corpus.set_trajectory_metadata(traj_id, value) {
        Ok(()) => RKRDB_OK,
        Err(e @ crate::error::Error::MissingFrame(_)) => {
            set_err_id(id, e);
            RKRDB_NOT_FOUND
        }
        Err(e) => {
            set_err_id(id, e);
            RKRDB_ERR
        }
    }
}

/// Write the caller-defined metadata object of `traj_id` as JSON into `buf`
/// (NUL-terminated). `out_len`, when not null, receives the JSON length
/// without the NUL, also when `buf` is too small (then `RKRDB_ERR`), so a
/// caller can size the buffer. `RKRDB_NOT_FOUND` when the trajectory does
/// not exist or carries no metadata. Added in ABI 1.4.
///
/// # Safety
///
/// When non-null, `buf` must point to at least `buflen` writable bytes and
/// `out_len` must point to writable storage for a `usize`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_trajectory_metadata(
    id: usize,
    traj_id: u64,
    buf: *mut c_char,
    buflen: usize,
    out_len: *mut usize,
) -> c_int {
    let corpus = match corpus_arc(id) {
        Ok(c) => c,
        Err(c) => return c,
    };
    let text = match corpus.trajectory_metadata(traj_id) {
        Ok(Some(v)) => v.to_string(),
        Ok(None) => return RKRDB_NOT_FOUND,
        Err(e @ crate::error::Error::MissingFrame(_)) => {
            set_err_id(id, e);
            return RKRDB_NOT_FOUND;
        }
        Err(e) => {
            set_err_id(id, e);
            return RKRDB_ERR;
        }
    };
    if !out_len.is_null() {
        unsafe { *out_len = text.len() };
    }
    if buf.is_null() || text.len() + 1 > buflen {
        set_err_id(id, "trajectory_metadata buffer too small");
        return RKRDB_ERR;
    }
    unsafe {
        ptr::copy_nonoverlapping(text.as_ptr(), buf as *mut u8, text.len());
        *buf.add(text.len()) = 0;
    }
    RKRDB_OK
}

/// Write the frame `units` object as JSON into `buf` (NUL-terminated).
///
/// # Safety
///
/// When non-null, `buf` must point to at least `buflen` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_frame_units(
    id: usize,
    traj_id: u64,
    frame_idx: u32,
    buf: *mut c_char,
    buflen: usize,
) -> c_int {
    if buf.is_null() || buflen == 0 {
        return RKRDB_NULL;
    }
    let corpus = match corpus_arc(id) {
        Ok(c) => c,
        Err(c) => return c,
    };
    match corpus.frame_units(FrameKey { traj_id, frame_idx }) {
        Ok(Some(v)) => {
            let s = v.to_string();
            if s.len() + 1 > buflen {
                set_err_id(id, "frame_units buffer too small");
                return RKRDB_ERR;
            }
            unsafe {
                ptr::copy_nonoverlapping(s.as_ptr(), buf as *mut u8, s.len());
                *buf.add(s.len()) = 0;
            }
            RKRDB_OK
        }
        Ok(None) => RKRDB_NOT_FOUND,
        Err(e) => {
            set_err_id(id, e);
            RKRDB_ERR
        }
    }
}

/// Select by required symbol (optional) and natoms range (use 0, UINT32_MAX for any).
/// Results stored internally; use rkrdb_result_count / rkrdb_result_key.
///
/// # Safety
///
/// `symbol` must be null or point to a NUL-terminated string valid for this call.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_select_basic(
    id: usize,
    traj_id: i64,
    symbol: *const c_char,
    natoms_min: u32,
    natoms_max: u32,
    limit: u32,
) -> c_int {
    with_handle(id, |h| {
        let mut sel = Select::new().natoms_range(natoms_min, natoms_max);
        if traj_id >= 0 {
            sel = sel.trajectory(traj_id as u64);
        }
        if !symbol.is_null() {
            let s = unsafe { CStr::from_ptr(symbol) };
            if let Ok(sym) = s.to_str() {
                if !sym.is_empty() {
                    sel = sel.require_symbol(sym);
                }
            }
        }
        if limit > 0 {
            sel = sel.limit(limit as usize);
        }
        match h.corpus.select(&sel) {
            Ok(keys) => {
                h.last_keys = keys;
                Ok(RKRDB_OK)
            }
            Err(e) => {
                set_err(h, e);
                Ok(RKRDB_ERR)
            }
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Select by exact xxHash3-128 (16 bytes LE).
///
/// # Safety
///
/// When non-null, `hash16` must point to at least 16 readable bytes.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_select_hash(id: usize, hash16: *const u8) -> c_int {
    if hash16.is_null() {
        return RKRDB_NULL;
    }
    let mut hb = [0u8; 16];
    unsafe { ptr::copy_nonoverlapping(hash16, hb.as_mut_ptr(), 16) };
    with_handle(id, |h| {
        let sel = Select::new().exact_hash(hb);
        match h.corpus.select(&sel) {
            Ok(keys) => {
                h.last_keys = keys;
                Ok(RKRDB_OK)
            }
            Err(e) => {
                set_err(h, e);
                Ok(RKRDB_ERR)
            }
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Metadata / section filters. Pass `use_energy_range=0` to ignore energy bounds.
/// Flags: bit0=require_forces, bit1=require_velocities, bit2=require_energy.
///
/// # Safety
///
/// `symbol` must be null or point to a NUL-terminated string valid for this call.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_select_meta(
    id: usize,
    traj_id: i64,
    symbol: *const c_char,
    natoms_min: u32,
    natoms_max: u32,
    energy_min: f64,
    energy_max: f64,
    use_energy_range: c_int,
    flags: u32,
    limit: u32,
) -> c_int {
    with_handle(id, |h| {
        let mut sel = Select::new().natoms_range(natoms_min, natoms_max);
        if traj_id >= 0 {
            sel = sel.trajectory(traj_id as u64);
        }
        if !symbol.is_null() {
            let s = unsafe { CStr::from_ptr(symbol) };
            if let Ok(sym) = s.to_str() {
                if !sym.is_empty() {
                    sel = sel.require_symbol(sym);
                }
            }
        }
        if use_energy_range != 0 {
            sel = sel.energy_range(energy_min, energy_max);
        }
        if flags & 1 != 0 {
            sel = sel.require_forces();
        }
        if flags & 2 != 0 {
            sel = sel.require_velocities();
        }
        if flags & 4 != 0 {
            sel = sel.require_energy();
        }
        if limit > 0 {
            sel = sel.limit(limit as usize);
        }
        match h.corpus.select(&sel) {
            Ok(keys) => {
                h.last_keys = keys;
                Ok(RKRDB_OK)
            }
            Err(e) => {
                set_err(h, e);
                Ok(RKRDB_ERR)
            }
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Rebuild secondary indexes from authoritative frame blobs.
///
/// # Safety
///
/// `id` must refer to an open handle obtained from `rkrdb_open` or
/// `rkrdb_open_readonly`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_reindex(id: usize) -> c_int {
    with_handle(id, |h| match h.corpus.reindex() {
        Ok(_) => Ok(RKRDB_OK),
        Err(e) => {
            set_err(h, e);
            Ok(RKRDB_ERR)
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Opt-in cook: derive RCSO into `frames_soa` from CON text in `frames` (CON remains authority).
///
/// # Safety
///
/// `id` must refer to an open handle obtained from `rkrdb_open` or
/// `rkrdb_open_readonly`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_cook_frame(id: usize, traj_id: u64, frame_idx: u32) -> c_int {
    with_handle(id, |h| {
        match h
            .corpus
            .cook_frame(crate::keys::FrameKey { traj_id, frame_idx })
        {
            Ok(_) => Ok(RKRDB_OK),
            Err(e) => {
                set_err(h, e);
                Ok(RKRDB_ERR)
            }
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Drop cooked tier only; CON text and indexes unchanged.
///
/// # Safety
///
/// `id` must refer to an open handle obtained from `rkrdb_open` or
/// `rkrdb_open_readonly`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_delete_cooked(id: usize, traj_id: u64, frame_idx: u32) -> c_int {
    with_handle(id, |h| {
        match h
            .corpus
            .delete_cooked_soa(crate::keys::FrameKey { traj_id, frame_idx })
        {
            Ok(()) => Ok(RKRDB_OK),
            Err(e) => {
                set_err(h, e);
                Ok(RKRDB_ERR)
            }
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Returns 1 if valid RCSO present, 0 if missing/corrupt, negative on error.
///
/// # Safety
///
/// `id` must refer to an open handle obtained from `rkrdb_open` or
/// `rkrdb_open_readonly`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_has_valid_cooked(id: usize, traj_id: u64, frame_idx: u32) -> c_int {
    with_handle(id, |h| {
        match h
            .corpus
            .has_valid_cooked_soa(crate::keys::FrameKey { traj_id, frame_idx })
        {
            Ok(true) => Ok(1),
            Ok(false) => Ok(0),
            Err(e) => {
                set_err(h, e);
                Ok(RKRDB_ERR)
            }
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Prefer cooked positions (no CON parse on hit); else parse CON.
/// Writes `*out_natoms * 3` doubles into `out_xyz` (row-major N×3). `capacity_atoms` is max N.
///
/// # Safety
///
/// When non-null, `out_xyz` must point to `3 * capacity_atoms` writable `f64`
/// values and `out_natoms` must point to writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_get_positions(
    id: usize,
    traj_id: u64,
    frame_idx: u32,
    out_xyz: *mut f64,
    capacity_atoms: u32,
    out_natoms: *mut u32,
) -> c_int {
    if out_xyz.is_null() || out_natoms.is_null() {
        return RKRDB_NULL;
    }
    with_handle(id, |h| {
        match h
            .corpus
            .get_positions(crate::keys::FrameKey { traj_id, frame_idx })
        {
            Ok(pos) => {
                let n = pos.len() as u32;
                if n > capacity_atoms {
                    set_err(
                        h,
                        crate::error::Error::Message("positions buffer too small".into()),
                    );
                    return Ok(RKRDB_ERR);
                }
                unsafe {
                    *out_natoms = n;
                    for (i, row) in pos.iter().enumerate() {
                        *out_xyz.add(i * 3) = row[0];
                        *out_xyz.add(i * 3 + 1) = row[1];
                        *out_xyz.add(i * 3 + 2) = row[2];
                    }
                }
                Ok(RKRDB_OK)
            }
            Err(e) => {
                set_err(h, e);
                Ok(RKRDB_ERR)
            }
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Prefer cooked forces when present; writes N×3 doubles. Sets *out_has_forces 0/1.
///
/// # Safety
///
/// When non-null, `out_xyz` must point to `3 * capacity_atoms` writable `f64`
/// values, `out_natoms` to writable storage for a `u32`, and `out_has_forces`
/// to writable storage for a `u8`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_get_forces(
    id: usize,
    traj_id: u64,
    frame_idx: u32,
    out_xyz: *mut f64,
    capacity_atoms: u32,
    out_natoms: *mut u32,
    out_has_forces: *mut u8,
) -> c_int {
    if out_xyz.is_null() || out_natoms.is_null() || out_has_forces.is_null() {
        return RKRDB_NULL;
    }
    with_handle(id, |h| {
        match h
            .corpus
            .get_forces(crate::keys::FrameKey { traj_id, frame_idx })
        {
            Ok(None) => {
                unsafe {
                    *out_has_forces = 0;
                    *out_natoms = 0;
                }
                Ok(RKRDB_OK)
            }
            Ok(Some(frc)) => {
                let n = frc.len() as u32;
                if n > capacity_atoms {
                    set_err(
                        h,
                        crate::error::Error::Message("forces buffer too small".into()),
                    );
                    return Ok(RKRDB_ERR);
                }
                unsafe {
                    *out_has_forces = 1;
                    *out_natoms = n;
                    for (i, row) in frc.iter().enumerate() {
                        *out_xyz.add(i * 3) = row[0];
                        *out_xyz.add(i * 3 + 1) = row[1];
                        *out_xyz.add(i * 3 + 2) = row[2];
                    }
                }
                Ok(RKRDB_OK)
            }
            Err(e) => {
                set_err(h, e);
                Ok(RKRDB_ERR)
            }
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Cook every frame that has CON text (`recook_all`).
///
/// # Safety
///
/// `id` must refer to an open handle obtained from `rkrdb_open` or
/// `rkrdb_open_readonly`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_recook_all(id: usize) -> c_int {
    with_handle(id, |h| match h.corpus.recook_all() {
        Ok(_) => Ok(RKRDB_OK),
        Err(e) => {
            set_err(h, e);
            Ok(RKRDB_ERR)
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Canonical composition formula for a stored frame (same as core `index_proj`).
/// Writes into `buf` (NUL-terminated). Returns RKRDB_OK, RKRDB_NOT_FOUND, RKRDB_ERR, or buffer size need as positive?
/// On success returns RKRDB_OK; if buflen too small returns RKRDB_ERR and sets last_error.
///
/// # Safety
///
/// When non-null, `buf` must point to at least `buflen` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_frame_formula(
    id: usize,
    traj_id: u64,
    frame_idx: u32,
    buf: *mut c_char,
    buflen: usize,
) -> c_int {
    if buf.is_null() || buflen == 0 {
        return RKRDB_NULL;
    }
    with_handle(id, |h| {
        match h
            .corpus
            .frame_formula(crate::keys::FrameKey { traj_id, frame_idx })
        {
            Ok(s) => {
                let bytes = s.as_bytes();
                if bytes.len() + 1 > buflen {
                    set_err(h, crate::error::Error::Message("buffer too small".into()));
                    return Ok(RKRDB_ERR);
                }
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf as *mut u8, bytes.len());
                    *buf.add(bytes.len()) = 0;
                }
                Ok(RKRDB_OK)
            }
            Err(e) => {
                set_err(h, e);
                Ok(RKRDB_ERR)
            }
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Campaign select: composition formula (NUL-terminated, may be null), optional fmax window.
/// `use_fmax_range` non-zero applies fmax_min/max. Flags: bit0 forces, bit1 velocities, bit2 energy.
/// Element constraints: pass `elem_sym` + `elem_count` + `elem_exact` (1=exact, 0=min) for one pair (null skips).
///
/// # Safety
///
/// `symbol`, `formula`, and `elem_sym` must each be null or point to a
/// NUL-terminated string valid for this call.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_select_campaign(
    id: usize,
    traj_id: i64,
    symbol: *const c_char,
    natoms_min: u32,
    natoms_max: u32,
    formula: *const c_char,
    energy_min: f64,
    energy_max: f64,
    use_energy_range: c_int,
    fmax_min: f64,
    fmax_max: f64,
    use_fmax_range: c_int,
    elem_sym: *const c_char,
    elem_count: u32,
    elem_exact: c_int,
    flags: u32,
    limit: u32,
) -> c_int {
    with_handle(id, |h| {
        let mut sel = Select::new().natoms_range(natoms_min, natoms_max);
        if traj_id >= 0 {
            sel = sel.trajectory(traj_id as u64);
        }
        if !symbol.is_null() {
            let s = unsafe { CStr::from_ptr(symbol) };
            if let Ok(sym) = s.to_str() {
                if !sym.is_empty() {
                    sel = sel.require_symbol(sym);
                }
            }
        }
        if !formula.is_null() {
            let s = unsafe { CStr::from_ptr(formula) };
            if let Ok(f) = s.to_str() {
                if !f.is_empty() {
                    sel = sel.exact_composition(f);
                }
            }
        }
        if use_energy_range != 0 {
            sel = sel.energy_range(energy_min, energy_max);
        }
        if use_fmax_range != 0 {
            sel = sel.fmax_range(fmax_min, fmax_max);
        }
        if !elem_sym.is_null() {
            let s = unsafe { CStr::from_ptr(elem_sym) };
            if let Ok(sym) = s.to_str() {
                if !sym.is_empty() {
                    if elem_exact != 0 {
                        sel = sel.element_exact(sym, elem_count);
                    } else {
                        sel = sel.element_min(sym, elem_count);
                    }
                }
            }
        }
        if flags & 1 != 0 {
            sel = sel.require_forces();
        }
        if flags & 2 != 0 {
            sel = sel.require_velocities();
        }
        if flags & 4 != 0 {
            sel = sel.require_energy();
        }
        if limit > 0 {
            sel = sel.limit(limit as usize);
        }
        match h.corpus.select(&sel) {
            Ok(keys) => {
                h.last_keys = keys;
                Ok(RKRDB_OK)
            }
            Err(e) => {
                set_err(h, e);
                Ok(RKRDB_ERR)
            }
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Number of keys from the last select on this handle, or `RKRDB_NULL` when the handle is closed.
///
/// # Safety
///
/// `id` must refer to an open handle obtained from `rkrdb_open` or
/// `rkrdb_open_readonly`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_result_count(id: usize) -> c_int {
    with_handle(id, |h| Ok(h.last_keys.len() as c_int)).unwrap_or(RKRDB_NULL)
}

/// Write traj_id and frame_idx for result index `i` (0-based).
///
/// # Safety
///
/// When non-null, `out_traj` must point to writable storage for a `u64` and
/// `out_frame` must point to writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_result_key(
    id: usize,
    i: usize,
    out_traj: *mut u64,
    out_frame: *mut u32,
) -> c_int {
    if out_traj.is_null() || out_frame.is_null() {
        return RKRDB_NULL;
    }
    with_handle(id, |h| {
        let k = match h.last_keys.get(i) {
            Some(k) => *k,
            None => return Ok(RKRDB_NOT_FOUND),
        };
        unsafe {
            *out_traj = k.traj_id;
            *out_frame = k.frame_idx;
        }
        Ok(RKRDB_OK)
    })
    .unwrap_or(RKRDB_NULL)
}

/// Hash frame blob at key; writes 16 LE bytes to out_hash16.
///
/// # Safety
///
/// When non-null, `out_hash16` must point to at least 16 writable bytes.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_frame_hash(
    id: usize,
    traj_id: u64,
    frame_idx: u32,
    out_hash16: *mut u8,
) -> c_int {
    if out_hash16.is_null() {
        return RKRDB_NULL;
    }
    let key = FrameKey { traj_id, frame_idx };
    with_handle(id, |h| match h.corpus.frame_hash(key) {
        Ok(hash) => {
            let b = hash.to_bytes();
            unsafe { ptr::copy_nonoverlapping(b.as_ptr(), out_hash16, 16) };
            Ok(RKRDB_OK)
        }
        Err(e) => {
            set_err(h, e);
            Ok(RKRDB_ERR)
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Copy frame CON text into buf (NUL-terminated). Returns length excluding NUL, or error code.
///
/// # Safety
///
/// When non-null, `buf` must point to at least `buflen` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_get_frame_text(
    id: usize,
    traj_id: u64,
    frame_idx: u32,
    buf: *mut c_char,
    buflen: usize,
) -> c_int {
    if buf.is_null() || buflen == 0 {
        return RKRDB_NULL;
    }
    let key = FrameKey { traj_id, frame_idx };
    with_handle(id, |h| match h.corpus.get_frame_text(key) {
        Ok(text) => {
            let bytes = text.as_bytes();
            if bytes.len() + 1 > buflen {
                set_err(h, "buffer too small");
                return Ok(RKRDB_ERR);
            }
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), buf as *mut u8, bytes.len());
                *buf.add(bytes.len()) = 0;
            }
            Ok(bytes.len() as c_int)
        }
        Err(e) => {
            set_err(h, e);
            Ok(RKRDB_ERR)
        }
    })
    .unwrap_or(RKRDB_NULL)
}

/// Parse stored CON text into a readcon-core `ConFrame`.
///
/// The pointer is allocated in this library. Free it with
/// [`rkrdb_free_frame`]. NULL on error.
///
/// # Safety
///
/// `id` must refer to an open handle obtained from `rkrdb_open` or
/// `rkrdb_open_readonly`. Any non-null pointer returned must be freed with
/// [`rkrdb_free_frame`].
#[no_mangle]
pub unsafe extern "C" fn rkrdb_get_frame(
    id: usize,
    traj_id: u64,
    frame_idx: u32,
) -> *mut std::ffi::c_void {
    let key = FrameKey { traj_id, frame_idx };
    with_handle(id, |h| match h.corpus.get_frame(key) {
        Ok(frame) => Ok(Box::into_raw(Box::new(frame)) as *mut std::ffi::c_void),
        Err(e) => {
            set_err(h, e);
            Ok(std::ptr::null_mut())
        }
    })
    .unwrap_or(std::ptr::null_mut())
}

/// Free a frame returned by [`rkrdb_get_frame`].
///
/// The frame was allocated in this library, so it is freed here. A null
/// pointer does nothing.
///
/// # Safety
///
/// `frame` is null, or a pointer returned by [`rkrdb_get_frame`] that has
/// not already been freed.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_free_frame(frame: *mut std::ffi::c_void) {
    if frame.is_null() {
        return;
    }
    drop(Box::from_raw(frame.cast::<readcon_core::types::ConFrame>()));
}

/// Collect one trajectory for the H5MD readers.
///
/// On failure the detailed message is already in `last_error` and the
/// code is [`RKRDB_ERR`], or [`RKRDB_NULL`] when `id` is not a live
/// handle. Callers return that code as-is. Writing it through
/// [`set_err_id`] replaces the message with the decimal status.
fn collect_h5md_handle(
    id: usize,
    traj_id: u64,
) -> std::result::Result<crate::export_h5md::H5mdArrays, c_int> {
    let (corpus, unit) = {
        let g = HANDLES.lock().map_err(|_| RKRDB_ERR)?;
        let slot = g.get(id).ok_or(RKRDB_NULL)?;
        let h = slot.as_ref().ok_or(RKRDB_NULL)?;
        (Arc::clone(&h.corpus), h.velocity_time_unit.clone())
    };
    corpus
        .collect_h5md_with(
            traj_id,
            &crate::export_h5md::H5mdCollectOpts {
                velocity_time_unit: unit,
            },
        )
        .map_err(|e| {
            set_err_id(id, e);
            RKRDB_ERR
        })
}

/// Pass a time unit through to `velocity_file_time_unit` for later `rkrdb_h5md_*` calls.
/// Below major 4 the core ignores it. At major 4 it must match `units.time`.
/// NULL clears the override.
///
/// # Safety
/// `unit` is null or points at a NUL-terminated string that stays valid for this call.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_set_velocity_time_unit(id: usize, unit: *const c_char) -> c_int {
    let parsed = if unit.is_null() {
        None
    } else {
        let c = unsafe { CStr::from_ptr(unit) };
        let s = match c.to_str() {
            Ok(s) => s,
            Err(_) => return RKRDB_ERR,
        };
        if readcon_core::units::unit_conversion_factor(s, "ps").is_err() {
            set_err_id(id, "velocity_time_unit is not a time unit");
            return RKRDB_ERR;
        }
        Some(s.to_string())
    };
    with_handle(id, |h| {
        h.velocity_time_unit = parsed;
        Ok(RKRDB_OK)
    })
    .unwrap_or(RKRDB_NULL)
}

/// `nframes` and `natoms` for one trajectory's H5MD arrays.
///
/// # Safety
///
/// When non-null, `out_nframes` and `out_natoms` must each point to writable
/// storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_h5md_shape(
    id: usize,
    traj_id: u64,
    out_nframes: *mut u32,
    out_natoms: *mut u32,
) -> c_int {
    if out_nframes.is_null() || out_natoms.is_null() {
        return RKRDB_NULL;
    }
    match collect_h5md_handle(id, traj_id) {
        Ok(a) => {
            unsafe {
                *out_nframes = a.n_frames as u32;
                *out_natoms = a.natoms as u32;
            }
            RKRDB_OK
        }
        Err(code) => code,
    }
}

/// Row-major `[T][N][3]` dest-Å positions from `collect_h5md`.
///
/// # Safety
///
/// When non-null, `out` must point to `cap` writable `f64` values, and
/// `out_nframes` and `out_natoms` must point to writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_h5md_positions(
    id: usize,
    traj_id: u64,
    out: *mut f64,
    cap: usize,
    out_nframes: *mut u32,
    out_natoms: *mut u32,
) -> c_int {
    if out.is_null() || out_nframes.is_null() || out_natoms.is_null() {
        return RKRDB_NULL;
    }
    match collect_h5md_handle(id, traj_id) {
        Ok(a) => {
            if a.positions.len() > cap {
                set_err_id(id, "h5md_positions buffer too small");
                return RKRDB_ERR;
            }
            unsafe {
                ptr::copy_nonoverlapping(a.positions.as_ptr(), out, a.positions.len());
                *out_nframes = a.n_frames as u32;
                *out_natoms = a.natoms as u32;
            }
            RKRDB_OK
        }
        Err(code) => code,
    }
}

unsafe fn h5md_copy_slice(
    id: usize,
    traj_id: u64,
    out: *mut f64,
    cap: usize,
    pick: fn(&crate::export_h5md::H5mdArrays) -> Option<&[f64]>,
    missing: &str,
) -> c_int {
    if out.is_null() {
        return RKRDB_NULL;
    }
    match collect_h5md_handle(id, traj_id) {
        Ok(a) => {
            let Some(sl) = pick(&a) else {
                set_err_id(id, missing);
                return RKRDB_NOT_FOUND;
            };
            if sl.len() > cap {
                set_err_id(id, "h5md buffer too small");
                return RKRDB_ERR;
            }
            unsafe {
                ptr::copy_nonoverlapping(sl.as_ptr(), out, sl.len());
            }
            RKRDB_OK
        }
        Err(code) => code,
    }
}

/// Copy H5MD box edges for one trajectory. `cap` is the number of `f64` slots in `out`.
///
/// # Safety
///
/// When non-null, `out` must point to at least `cap` writable `f64` values.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_h5md_edges(
    id: usize,
    traj_id: u64,
    out: *mut f64,
    cap: usize,
) -> c_int {
    h5md_copy_slice(id, traj_id, out, cap, |a| Some(a.edges.as_slice()), "")
}

/// Copy H5MD forces for one trajectory. Returns an error when the trajectory has no forces.
///
/// # Safety
///
/// When non-null, `out` must point to at least `cap` writable `f64` values.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_h5md_forces(
    id: usize,
    traj_id: u64,
    out: *mut f64,
    cap: usize,
) -> c_int {
    h5md_copy_slice(id, traj_id, out, cap, |a| a.forces.as_deref(), "no forces")
}

/// Copy H5MD velocities for one trajectory. Returns an error when the trajectory has no velocities.
///
/// # Safety
///
/// When non-null, `out` must point to at least `cap` writable `f64` values.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_h5md_velocities(
    id: usize,
    traj_id: u64,
    out: *mut f64,
    cap: usize,
) -> c_int {
    h5md_copy_slice(
        id,
        traj_id,
        out,
        cap,
        |a| a.velocities.as_deref(),
        "no velocities",
    )
}

/// Integer Z, length `N` (`collect_h5md` species_z).
///
/// # Safety
///
/// When non-null, `out` must point to `cap` writable `i32` values and
/// `out_natoms` must point to writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_h5md_species(
    id: usize,
    traj_id: u64,
    out: *mut i32,
    cap: usize,
    out_natoms: *mut u32,
) -> c_int {
    if out.is_null() || out_natoms.is_null() {
        return RKRDB_NULL;
    }
    match collect_h5md_handle(id, traj_id) {
        Ok(a) => {
            if a.species_z.len() > cap {
                set_err_id(id, "h5md_species buffer too small");
                return RKRDB_ERR;
            }
            unsafe {
                ptr::copy_nonoverlapping(a.species_z.as_ptr(), out, a.species_z.len());
                *out_natoms = a.species_z.len() as u32;
            }
            RKRDB_OK
        }
        Err(code) => code,
    }
}

/// Copy one frame's velocities. `out_has_velocities` is 1 when the frame stored them.
///
/// # Safety
///
/// When non-null, `out_xyz` must point to `3 * capacity_atoms` writable `f64`
/// values, `out_natoms` to writable storage for a `u32`, and
/// `out_has_velocities` to writable storage for a `u8`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_get_velocities(
    id: usize,
    traj_id: u64,
    frame_idx: u32,
    out_xyz: *mut f64,
    capacity_atoms: u32,
    out_natoms: *mut u32,
    out_has_velocities: *mut u8,
) -> c_int {
    if out_xyz.is_null() || out_natoms.is_null() || out_has_velocities.is_null() {
        return RKRDB_NULL;
    }
    let corpus = match corpus_arc(id) {
        Ok(c) => c,
        Err(c) => return c,
    };
    match corpus.get_velocities(FrameKey { traj_id, frame_idx }) {
        Ok(Some(rows)) => {
            if rows.len() > capacity_atoms as usize {
                set_err_id(id, "velocities buffer too small");
                return RKRDB_ERR;
            }
            unsafe {
                *out_has_velocities = 1;
                *out_natoms = rows.len() as u32;
                for (i, r) in rows.iter().enumerate() {
                    *out_xyz.add(i * 3) = r[0];
                    *out_xyz.add(i * 3 + 1) = r[1];
                    *out_xyz.add(i * 3 + 2) = r[2];
                }
            }
            RKRDB_OK
        }
        Ok(None) => {
            unsafe {
                *out_has_velocities = 0;
                *out_natoms = 0;
            }
            RKRDB_OK
        }
        Err(e) => {
            set_err_id(id, e);
            RKRDB_ERR
        }
    }
}

/// Dest-`ps` times from `collect_h5md` (CON time or `i * timestep`, else index).
///
/// # Safety
///
/// When non-null, `out` must point to `cap` writable `f64` values and `out_n`
/// must point to writable storage for a `u32`.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_h5md_times(
    id: usize,
    traj_id: u64,
    out: *mut f64,
    cap: usize,
    out_n: *mut u32,
) -> c_int {
    if out.is_null() || out_n.is_null() {
        return RKRDB_NULL;
    }
    match collect_h5md_handle(id, traj_id) {
        Ok(a) => {
            if a.times.len() > cap {
                set_err_id(id, "h5md_times buffer too small");
                return RKRDB_ERR;
            }
            unsafe {
                ptr::copy_nonoverlapping(a.times.as_ptr(), out, a.times.len());
                *out_n = a.times.len() as u32;
            }
            RKRDB_OK
        }
        Err(code) => code,
    }
}

/// xxHash3-128 of arbitrary bytes (LE 16 bytes) — for clients hashing off-line blobs.
///
/// # Safety
///
/// When non-null, `data` must point to `len` readable bytes and `out_hash16`
/// must point to at least 16 writable bytes.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_xxh3_128(data: *const u8, len: usize, out_hash16: *mut u8) -> c_int {
    if data.is_null() || out_hash16.is_null() {
        return RKRDB_NULL;
    }
    let slice = unsafe { std::slice::from_raw_parts(data, len) };
    let h = hash_frame_bytes(slice);
    let b = h.to_bytes();
    unsafe { ptr::copy_nonoverlapping(b.as_ptr(), out_hash16, 16) };
    RKRDB_OK
}

/// Content hash of the first frame in `len` bytes of UTF-8 CON text, as
/// [`ConCorpus::hash_con_text`] computes it. No NUL terminator is read.
/// Text that is not UTF-8 or holds no frame returns `RKRDB_ERR`.
///
/// # Safety
///
/// `text` must point to `len` readable bytes and `out_hash16` to 16
/// writable bytes.
#[no_mangle]
pub unsafe extern "C" fn rkrdb_hash_con_text(
    text: *const c_char,
    len: usize,
    out_hash16: *mut u8,
) -> c_int {
    if text.is_null() || out_hash16.is_null() {
        return RKRDB_NULL;
    }
    let bytes = unsafe { std::slice::from_raw_parts(text.cast::<u8>(), len) };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return RKRDB_ERR;
    };
    match ConCorpus::hash_con_text(text) {
        Ok(h) => {
            let b = h.to_bytes();
            unsafe { ptr::copy_nonoverlapping(b.as_ptr(), out_hash16, 16) };
            RKRDB_OK
        }
        Err(_) => RKRDB_ERR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::path::PathBuf;

    #[test]
    fn abi_stamp_equals_the_constants() {
        assert_eq!(rkrdb_abi_version_major(), RKRDB_ABI_VERSION_MAJOR);
        assert_eq!(rkrdb_abi_version_minor(), RKRDB_ABI_VERSION_MINOR);
        assert_eq!(rkrdb_abi_layout_revision(), RKRDB_ABI_LAYOUT_REVISION);
        let stamp = unsafe { CStr::from_ptr(rkrdb_abi_stamp()) }
            .to_str()
            .unwrap();
        assert_eq!(
            stamp,
            format!(
                "readcon-db/abi-{}.{}/layout-{}",
                RKRDB_ABI_VERSION_MAJOR, RKRDB_ABI_VERSION_MINOR, RKRDB_ABI_LAYOUT_REVISION
            )
        );
        assert_eq!(
            rkrdb_abi_compatible(
                RKRDB_ABI_VERSION_MAJOR,
                RKRDB_ABI_VERSION_MINOR,
                RKRDB_ABI_LAYOUT_REVISION
            ),
            1
        );
    }

    #[test]
    fn abi_header_carries_the_stamp() {
        let header =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/include/readcon-db.h"))
                .unwrap();
        for (name, value) in [
            ("RKRDB_ABI_VERSION_MAJOR", RKRDB_ABI_VERSION_MAJOR),
            ("RKRDB_ABI_VERSION_MINOR", RKRDB_ABI_VERSION_MINOR),
            ("RKRDB_ABI_LAYOUT_REVISION", RKRDB_ABI_LAYOUT_REVISION),
        ] {
            let want = format!("#define {name} {value}");
            assert!(header.contains(&want), "readcon-db.h lacks {want}");
        }
        for f in [
            "rkrdb_abi_version_major(void)",
            "rkrdb_abi_version_minor(void)",
            "rkrdb_abi_layout_revision(void)",
            "rkrdb_abi_stamp(void)",
            "rkrdb_abi_compatible(uint32_t major",
            "rkrdb_free_frame(void *frame)",
        ] {
            assert!(header.contains(f), "readcon-db.h lacks {f}");
        }
    }

    #[test]
    fn a_lower_caller_minor_is_accepted() {
        let library = (2, 3, 5);
        assert!(abi_accepts(library, (2, 2, 5)));
        assert!(abi_accepts(library, (2, 0, 5)));
        assert!(abi_accepts(library, (2, 3, 5)));
    }

    #[test]
    fn a_higher_minor_other_major_or_other_layout_is_refused() {
        let library = (2, 3, 5);
        assert!(!abi_accepts(library, (2, 4, 5)));
        assert!(!abi_accepts(library, (1, 3, 5)));
        assert!(!abi_accepts(library, (3, 3, 5)));
        assert!(!abi_accepts(library, (2, 3, 4)));
        assert!(!abi_accepts(library, (2, 3, 6)));
    }

    #[test]
    fn the_exported_check_refuses_a_foreign_stamp() {
        assert_eq!(
            rkrdb_abi_compatible(
                RKRDB_ABI_VERSION_MAJOR + 1,
                RKRDB_ABI_VERSION_MINOR,
                RKRDB_ABI_LAYOUT_REVISION
            ),
            0
        );
        assert_eq!(
            rkrdb_abi_compatible(
                RKRDB_ABI_VERSION_MAJOR,
                RKRDB_ABI_VERSION_MINOR + 1,
                RKRDB_ABI_LAYOUT_REVISION
            ),
            0
        );
        assert_eq!(
            rkrdb_abi_compatible(
                RKRDB_ABI_VERSION_MAJOR,
                RKRDB_ABI_VERSION_MINOR,
                RKRDB_ABI_LAYOUT_REVISION + 1
            ),
            0
        );
    }

    fn natural_dest_velocity(native: f64) -> f64 {
        let t_ps = readcon_core::units::unit_conversion_factor(
            crate::units_canon::NATURAL_TIME_UNIT,
            "ps",
        )
        .unwrap();
        native / t_ps
    }

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("resources/test")
            .join(name)
    }

    #[test]
    fn c_abi_append_str_and_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = CString::new(dir.path().to_str().unwrap()).unwrap();
        let text = std::fs::read_to_string(fixture("tiny_cuh2.con")).unwrap();
        let ctext = CString::new(text).unwrap();
        let src = CString::new("mem").unwrap();
        let mut id = 0usize;
        let mut n = 0u32;
        unsafe {
            assert_eq!(rkrdb_open(path.as_ptr(), &mut id), RKRDB_OK);
            assert_eq!(
                rkrdb_append_trajectory_str(id, 1, ctext.as_ptr(), src.as_ptr(), &mut n),
                RKRDB_OK
            );
            assert!(n >= 1);
            let handle = rkrdb_get_frame(id, 1, 0);
            assert!(!handle.is_null());
            let mut n2 = 0u32;
            assert_eq!(
                rkrdb_append_trajectory_frame(id, 2, handle, src.as_ptr(), &mut n2),
                RKRDB_OK
            );
            assert!(n2 >= 1);
            rkrdb_free_frame(handle);
            let again = rkrdb_get_frame(id, 2, 0);
            assert!(!again.is_null());
            rkrdb_free_frame(again);
            rkrdb_free_frame(ptr::null_mut());
            rkrdb_close(id);
        }
    }

    #[test]
    fn c_abi_extend_frame_preserves_sequential_indices() {
        let dir = tempfile::tempdir().unwrap();
        let path = CString::new(dir.path().to_str().unwrap()).unwrap();
        let text =
            CString::new(std::fs::read_to_string(fixture("tiny_cuh2.con")).unwrap()).unwrap();
        let mut id = 0usize;
        let mut n = 0u32;
        unsafe {
            assert_eq!(rkrdb_open(path.as_ptr(), &mut id), RKRDB_OK);
            assert_eq!(
                rkrdb_append_trajectory_str(id, 1, text.as_ptr(), ptr::null(), &mut n),
                RKRDB_OK
            );
            let handle = rkrdb_get_frame(id, 1, 0);
            assert!(!handle.is_null());
            let frame = Box::from_raw(handle as *mut readcon_core::types::ConFrame);
            let frame_ptr = (&*frame as *const readcon_core::types::ConFrame).cast();
            for expected in 1..=3 {
                assert_eq!(
                    rkrdb_extend_trajectory_frame(id, 2, frame_ptr, ptr::null(), &mut n),
                    RKRDB_OK
                );
                assert_eq!(n, expected);
            }
            for index in 0..3 {
                let stored = rkrdb_get_frame(id, 2, index);
                assert!(!stored.is_null());
                drop(Box::from_raw(stored as *mut readcon_core::types::ConFrame));
            }
            assert_eq!(
                rkrdb_extend_trajectory_frame(id, 2, ptr::null(), ptr::null(), &mut n),
                RKRDB_NULL
            );
            assert_eq!(n, 3);
            rkrdb_close(id);
        }
    }

    #[test]
    fn c_abi_extend_trajectory_str_appends_and_rejects_a_bad_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = CString::new(dir.path().to_str().unwrap()).unwrap();
        let text =
            CString::new(std::fs::read_to_string(fixture("tiny_cuh2.con")).unwrap()).unwrap();
        let bad = CString::new("this is not a con frame\n").unwrap();
        let mut id = 0usize;
        let mut n = 0u32;
        unsafe {
            assert_eq!(rkrdb_open(path.as_ptr(), &mut id), RKRDB_OK);
            assert_eq!(
                rkrdb_append_trajectory_str(id, 1, text.as_ptr(), ptr::null(), &mut n),
                RKRDB_OK
            );
            let first = n;
            let mut buf = vec![0i8; 4096];
            let n0 = rkrdb_get_frame_text(id, 1, 0, buf.as_mut_ptr(), buf.len());
            assert!(n0 > 0);
            assert_eq!(
                rkrdb_extend_trajectory_str(id, 1, bad.as_ptr(), ptr::null(), &mut n),
                RKRDB_ERR
            );
            assert_eq!(n, first);
            let mut again = vec![0i8; 4096];
            let n1 = rkrdb_get_frame_text(id, 1, 0, again.as_mut_ptr(), again.len());
            assert_eq!(n0, n1);
            assert_eq!(buf, again);
            assert_eq!(
                rkrdb_extend_trajectory_str(id, 1, text.as_ptr(), ptr::null(), &mut n),
                RKRDB_OK
            );
            assert!(n > first);
            rkrdb_close(id);
        }
    }

    #[test]
    fn c_abi_trajectory_metadata_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = CString::new(dir.path().to_str().unwrap()).unwrap();
        let con = CString::new(fixture("tiny_cuh2.con").to_str().unwrap()).unwrap();
        let summary = CString::new(r#"{"barrier_eV":1.5,"oracle_calls":12}"#).unwrap();
        let not_object = CString::new("[1,2]").unwrap();
        let mut id = 0usize;
        let mut n = 0u32;
        unsafe {
            assert_eq!(rkrdb_open(path.as_ptr(), &mut id), RKRDB_OK);
            assert_eq!(
                rkrdb_append_trajectory(id, 2, con.as_ptr(), &mut n),
                RKRDB_OK
            );
            let mut len = 0usize;
            assert_eq!(
                rkrdb_trajectory_metadata(id, 2, ptr::null_mut(), 0, &mut len),
                RKRDB_NOT_FOUND
            );
            assert_eq!(
                rkrdb_set_trajectory_metadata(id, 7, summary.as_ptr()),
                RKRDB_NOT_FOUND
            );
            assert_eq!(
                rkrdb_set_trajectory_metadata(id, 2, not_object.as_ptr()),
                RKRDB_ERR
            );
            assert_eq!(
                rkrdb_set_trajectory_metadata(id, 2, ptr::null()),
                RKRDB_NULL
            );
            assert_eq!(
                rkrdb_set_trajectory_metadata(id, 2, summary.as_ptr()),
                RKRDB_OK
            );
            let mut small = vec![0i8; 4];
            assert_eq!(
                rkrdb_trajectory_metadata(id, 2, small.as_mut_ptr(), small.len(), &mut len),
                RKRDB_ERR
            );
            let mut buf = vec![0i8; len + 1];
            assert_eq!(
                rkrdb_trajectory_metadata(id, 2, buf.as_mut_ptr(), buf.len(), &mut len),
                RKRDB_OK
            );
            let text = CStr::from_ptr(buf.as_ptr()).to_str().unwrap();
            assert_eq!(text.len(), len);
            let back: serde_json::Value = serde_json::from_str(text).unwrap();
            assert_eq!(back["barrier_eV"], 1.5);
            assert_eq!(back["oracle_calls"], 12);
            rkrdb_close(id);
        }
    }

    #[test]
    fn c_abi_append_units_canonical() {
        let dir = tempfile::tempdir().unwrap();
        let path = CString::new(dir.path().to_str().unwrap()).unwrap();
        let con = CString::new(fixture("tiny_cuh2.con").to_str().unwrap()).unwrap();
        let units = CString::new(r#"{"length":"A","energy":"ev","time":"femtosecond"}"#).unwrap();
        let mut id = 0usize;
        let mut n = 0u32;
        unsafe {
            assert_eq!(rkrdb_open(path.as_ptr(), &mut id), RKRDB_OK);
            assert_eq!(
                rkrdb_append_trajectory_units(id, 1, con.as_ptr(), units.as_ptr(), &mut n),
                RKRDB_OK
            );
            assert!(n >= 1);
            let mut buf = vec![0i8; 256];
            assert_eq!(
                rkrdb_frame_units(id, 1, 0, buf.as_mut_ptr(), buf.len()),
                RKRDB_OK
            );
            let s = CStr::from_ptr(buf.as_ptr()).to_str().unwrap();
            assert!(s.contains("angstrom"), "{s}");
            assert!(s.contains("eV"), "{s}");
            assert!(s.contains("fs"), "{s}");
            assert!(!s.contains("\"A\""), "{s}");
            let mut times = [0.0f64; 8];
            let mut nt = 0u32;
            assert_eq!(
                rkrdb_h5md_times(id, 1, times.as_mut_ptr(), times.len(), &mut nt),
                RKRDB_OK
            );
            assert!(nt >= 1);
            assert!(
                (times[0] - 0.0).abs() < 1e-12,
                "undeclared header.time dest ps times[0]={}",
                times[0]
            );
            assert_eq!(rkrdb_recook_all(id), RKRDB_OK);
            let need1 = rkrdb_pack_frame(id, 1, 0, std::ptr::null_mut(), 0);
            assert!(need1 > 0, "pack_frame size={need1}");
            let mut one = vec![0u8; need1 as usize];
            let n1 = rkrdb_pack_frame(id, 1, 0, one.as_mut_ptr(), one.len());
            assert_eq!(n1, need1);
            let mut xyz1 = vec![0.0f64; 32];
            let mut nxyz1 = 0u32;
            assert_eq!(
                rkrdb_unpack_positions(one.as_ptr(), n1 as usize, xyz1.as_mut_ptr(), 8, &mut nxyz1),
                RKRDB_OK
            );
            assert!(nxyz1 >= 1);
            assert!(
                (xyz1[0] - 0.6394).abs() < 1e-3,
                "pack_frame dest x0={}",
                xyz1[0]
            );
            let multi = CString::new(fixture("tiny_multi_cuh2.con").to_str().unwrap()).unwrap();
            let mut n2 = 0u32;
            assert_eq!(
                rkrdb_append_trajectory(id, 3, multi.as_ptr(), &mut n2),
                RKRDB_OK
            );
            let tids = [3u64, 3];
            let fids = [0u32, 1];
            let need =
                rkrdb_pack_frames(id, tids.as_ptr(), fids.as_ptr(), 2, std::ptr::null_mut(), 0);
            assert!(need > 0, "pack_frames size={need}");
            let mut pbuf = vec![0u8; need as usize];
            let npack = rkrdb_pack_frames(
                id,
                tids.as_ptr(),
                fids.as_ptr(),
                2,
                pbuf.as_mut_ptr(),
                pbuf.len(),
            );
            assert_eq!(npack, need);
            let mut nfr = 0u32;
            assert_eq!(
                rkrdb_unpack_batch_nframes(pbuf.as_ptr(), npack as usize, &mut nfr),
                RKRDB_OK
            );
            assert_eq!(nfr, 2);
            let mut item = vec![0.0f64; 32];
            let mut nitem = 0u32;
            assert_eq!(
                rkrdb_unpack_batch_item(
                    pbuf.as_ptr(),
                    npack as usize,
                    0,
                    item.as_mut_ptr(),
                    8,
                    &mut nitem
                ),
                RKRDB_OK
            );
            assert!(nitem >= 1);
            assert!((item[0] - 0.6394).abs() < 1e-3, "dest x0={}", item[0]);
            let mut item1 = vec![0.0f64; 32];
            let mut nitem1 = 0u32;
            assert_eq!(
                rkrdb_unpack_batch_item(
                    pbuf.as_ptr(),
                    npack as usize,
                    1,
                    item1.as_mut_ptr(),
                    8,
                    &mut nitem1
                ),
                RKRDB_OK
            );
            assert!(nitem1 >= 1);
            let mut native1 = vec![0.0f64; 32];
            let mut nn1 = 0u32;
            assert_eq!(
                rkrdb_get_positions(id, 3, 1, native1.as_mut_ptr(), 8, &mut nn1),
                RKRDB_OK
            );
            assert_eq!(nitem1, nn1);
            assert!(
                (item1[0] - native1[0]).abs() < 1e-9,
                "item1 x0={} native={}",
                item1[0],
                native1[0]
            );
            assert!((item1[6] - 8.8549).abs() < 1e-4, "frame1 H x={}", item1[6]);
            let mut times3 = [0.0f64; 8];
            let mut nt3 = 0u32;
            assert_eq!(
                rkrdb_h5md_times(id, 3, times3.as_mut_ptr(), times3.len(), &mut nt3),
                RKRDB_OK
            );
            assert!(nt3 >= 2);
            assert!((times3[0] - 0.0).abs() < 1e-12);
            assert!((times3[1] - 1.0).abs() < 1e-12);
            let mut nf3 = 0u32;
            let mut na3 = 0u32;
            assert_eq!(rkrdb_h5md_shape(id, 3, &mut nf3, &mut na3), RKRDB_OK);
            assert!(nf3 >= 2 && na3 >= 3);
            let mut pos3 = vec![0.0f64; (nf3 as usize) * (na3 as usize) * 3];
            assert_eq!(
                rkrdb_h5md_positions(id, 3, pos3.as_mut_ptr(), pos3.len(), &mut nf3, &mut na3),
                RKRDB_OK
            );
            assert!((pos3[0] - 0.6394).abs() < 1e-4);
            let i_h1 = (na3 as usize) * 3 + 2 * 3;
            assert!(
                (pos3[i_h1] - 8.8549).abs() < 1e-4,
                "c_abi T>1 dest H x={}",
                pos3[i_h1]
            );
            let mut nf = 0u32;
            let mut na = 0u32;
            assert_eq!(rkrdb_h5md_shape(id, 1, &mut nf, &mut na), RKRDB_OK);
            assert!(nf >= 1 && na >= 1);
            let mut pos = vec![0.0f64; (nf as usize) * (na as usize) * 3];
            assert_eq!(
                rkrdb_h5md_positions(id, 1, pos.as_mut_ptr(), pos.len(), &mut nf, &mut na),
                RKRDB_OK
            );
            assert_eq!(pos.len(), (nf as usize) * (na as usize) * 3);
            // stamped A → dest Å; first Cu x on tiny_cuh2.con
            assert!((pos[0] - 0.6394).abs() < 1e-4, "dest A x0={}", pos[0]);
            assert!(pos.iter().any(|&x| x != 0.0));
            let mut xyz = vec![0.0f64; 32];
            let mut npos = 0u32;
            assert_eq!(
                rkrdb_get_positions(id, 1, 0, xyz.as_mut_ptr(), 8, &mut npos),
                RKRDB_OK
            );
            assert!(npos >= 1);
            assert!((xyz[0] - 0.6394).abs() < 1e-4);
            let mut fr0 = vec![0.0f64; 32];
            let mut nf0 = 0u32;
            let mut hf0 = 1u8;
            assert_eq!(
                rkrdb_get_forces(id, 1, 0, fr0.as_mut_ptr(), 8, &mut nf0, &mut hf0),
                RKRDB_OK
            );
            assert_eq!(hf0, 0);
            let mut no_f = [0.0f64; 8];
            assert_eq!(
                rkrdb_h5md_forces(id, 1, no_f.as_mut_ptr(), no_f.len()),
                RKRDB_NOT_FOUND
            );
            let mut no_v = [0.0f64; 8];
            assert_eq!(
                rkrdb_h5md_velocities(id, 1, no_v.as_mut_ptr(), no_v.len()),
                RKRDB_NOT_FOUND
            );
            let mut edges = vec![0.0f64; (nf as usize) * 9];
            assert_eq!(
                rkrdb_h5md_edges(id, 1, edges.as_mut_ptr(), edges.len()),
                RKRDB_OK
            );
            assert!((edges[0] - 15.3456).abs() < 1e-4, "edge a_x={}", edges[0]);
            let mut z = vec![0i32; na as usize];
            let mut nz = 0u32;
            assert_eq!(
                rkrdb_h5md_species(id, 1, z.as_mut_ptr(), z.len(), &mut nz),
                RKRDB_OK
            );
            assert_eq!(nz, na);
            assert!(z.contains(&29), "{z:?}");
            assert!(z.contains(&1), "{z:?}");
            let forces = CString::new(fixture("tiny_cuh2_forces.con").to_str().unwrap()).unwrap();
            let ext_u = CString::new(r#"{"length":"A","energy":"ev"}"#).unwrap();
            let mut n2 = 0u32;
            assert_eq!(
                rkrdb_extend_trajectory_units(id, 1, forces.as_ptr(), ext_u.as_ptr(), &mut n2),
                RKRDB_OK
            );
            assert!(n2 >= 1);
            let mut buf2 = vec![0i8; 256];
            assert_eq!(
                rkrdb_frame_units(id, 1, 1, buf2.as_mut_ptr(), buf2.len()),
                RKRDB_OK
            );
            let s2 = CStr::from_ptr(buf2.as_ptr()).to_str().unwrap();
            assert!(s2.contains("angstrom"), "{s2}");
            let mut frc = vec![0.0f64; 256];
            assert_eq!(
                rkrdb_h5md_forces(id, 1, frc.as_mut_ptr(), frc.len()),
                RKRDB_OK
            );
            let dest_f0 = -1.234567 * 96.485_332;
            assert!(
                frc.iter().any(|&x| (x - dest_f0).abs() < 1e-3),
                "missing dest force ~{dest_f0}, got {:?}",
                &frc[..12]
            );
            let units2 = CString::new(r#"{"length":"nm","energy":"eV"}"#).unwrap();
            let mut nset = 0u32;
            assert_eq!(rkrdb_set_units(id, 1, units2.as_ptr(), &mut nset), RKRDB_OK);
            let mut nf2 = 0u32;
            let mut na2 = 0u32;
            assert_eq!(rkrdb_h5md_shape(id, 1, &mut nf2, &mut na2), RKRDB_OK);
            let mut pos2 = vec![0.0f64; (nf2 as usize) * (na2 as usize) * 3];
            assert_eq!(
                rkrdb_h5md_positions(id, 1, pos2.as_mut_ptr(), pos2.len(), &mut nf2, &mut na2),
                RKRDB_OK
            );
            assert!(
                (pos2[0] - 0.6394).abs() < 1e-4,
                "dest A after set_units x0={}",
                pos2[0]
            );
            let mut frc2 = vec![0.0f64; 256];
            assert_eq!(
                rkrdb_h5md_forces(id, 1, frc2.as_mut_ptr(), frc2.len()),
                RKRDB_OK
            );
            let i_hfx = (na2 as usize) * 3 + 2 * 3;
            assert!(
                (frc2[i_hfx] - dest_f0).abs() < 1e-3,
                "dest force of force-bearing frame H Fx after set_units: {} vs {dest_f0}",
                frc2[i_hfx]
            );
            assert!(
                frc2[..na2 as usize * 3].iter().all(|&x| x.abs() < 1e-12),
                "frame 0 dest force must stay zero-pad, got {:?}",
                &frc2[..na2 as usize * 3]
            );
            rkrdb_close(id);
            let mut idro = 0usize;
            assert_eq!(rkrdb_open_readonly(path.as_ptr(), &mut idro), RKRDB_OK);
            let mut nfr = 0u32;
            let mut nar = 0u32;
            let mut posr = vec![0.0f64; 64];
            assert_eq!(
                rkrdb_h5md_positions(idro, 1, posr.as_mut_ptr(), posr.len(), &mut nfr, &mut nar),
                RKRDB_OK
            );
            assert!(
                (posr[0] - 0.6394).abs() < 1e-4,
                "readonly dest x0={}",
                posr[0]
            );
            assert_eq!(rkrdb_close(idro), RKRDB_OK);
            let velcon = CString::new(fixture("tiny_cuh2.convel").to_str().unwrap()).unwrap();
            let mut id2 = 0usize;
            let mut n3 = 0u32;
            assert_eq!(rkrdb_open(path.as_ptr(), &mut id2), RKRDB_OK);
            assert_eq!(
                rkrdb_append_trajectory(id2, 2, velcon.as_ptr(), &mut n3),
                RKRDB_OK
            );
            let mut vel = vec![0.0f64; 64];
            assert_eq!(
                rkrdb_h5md_velocities(id2, 2, vel.as_mut_ptr(), vel.len()),
                RKRDB_OK
            );
            let expect = natural_dest_velocity(0.001234);
            assert!((vel[0] - expect).abs() < 1e-9, "got {}", vel[0]);
            let mut native = vec![0.0f64; 32];
            let mut nv = 0u32;
            let mut has_v = 0u8;
            assert_eq!(
                rkrdb_get_velocities(id2, 2, 0, native.as_mut_ptr(), 8, &mut nv, &mut has_v),
                RKRDB_OK
            );
            assert_eq!(has_v, 1);
            assert!(nv >= 1);
            assert!(
                (native[0] - 0.001234).abs() < 1e-9,
                "native vx0={}",
                native[0]
            );
            let mut tiny = [0.0f64; 1];
            let mut ntiny = 0u32;
            let mut htiny = 0u8;
            assert_eq!(
                rkrdb_get_velocities(id2, 2, 0, tiny.as_mut_ptr(), 0, &mut ntiny, &mut htiny),
                RKRDB_ERR
            );
            let mut ebuf = vec![0i8; 128];
            assert!(rkrdb_last_error(id2, ebuf.as_mut_ptr(), ebuf.len()) >= 0);
            let es = CStr::from_ptr(ebuf.as_ptr()).to_str().unwrap();
            assert!(es.contains("too small"), "{es}");
            let mut none = vec![0.0f64; 8];
            let mut nn = 99u32;
            let mut has_none = 1u8;
            assert_eq!(
                rkrdb_get_velocities(id2, 1, 0, none.as_mut_ptr(), 2, &mut nn, &mut has_none),
                RKRDB_OK
            );
            assert_eq!(has_none, 0);
            assert_eq!(nn, 0);
            assert_eq!(rkrdb_close(id2), RKRDB_OK);
        }
    }

    #[test]
    fn c_abi_set_units_keeps_dest_vel_time_edges() {
        let dir = tempfile::tempdir().unwrap();
        let path = CString::new(dir.path().to_str().unwrap()).unwrap();
        let velcon = CString::new(fixture("tiny_cuh2.convel").to_str().unwrap()).unwrap();
        let mut id = 0usize;
        let mut n = 0u32;
        unsafe {
            assert_eq!(rkrdb_open(path.as_ptr(), &mut id), RKRDB_OK);
            assert_eq!(
                rkrdb_append_trajectory(id, 1, velcon.as_ptr(), &mut n),
                RKRDB_OK
            );
            let mut vel0 = vec![0.0f64; 64];
            assert_eq!(
                rkrdb_h5md_velocities(id, 1, vel0.as_mut_ptr(), vel0.len()),
                RKRDB_OK
            );
            let mut edges0 = vec![0.0f64; 32];
            assert_eq!(
                rkrdb_h5md_edges(id, 1, edges0.as_mut_ptr(), edges0.len()),
                RKRDB_OK
            );
            let mut times0 = [0.0f64; 8];
            let mut nt = 0u32;
            assert_eq!(
                rkrdb_h5md_times(id, 1, times0.as_mut_ptr(), times0.len(), &mut nt),
                RKRDB_OK
            );
            let units = CString::new(r#"{"length":"nm","energy":"eV","time":"ps"}"#).unwrap();
            let mut nset = 0u32;
            assert_eq!(rkrdb_set_units(id, 1, units.as_ptr(), &mut nset), RKRDB_OK);
            let mut vel1 = vec![0.0f64; 64];
            assert_eq!(
                rkrdb_h5md_velocities(id, 1, vel1.as_mut_ptr(), vel1.len()),
                RKRDB_OK
            );
            let expect = natural_dest_velocity(0.001234);
            assert!((vel0[0] - expect).abs() < 1e-9, "got {}", vel0[0]);
            assert!(
                (vel0[0] - vel1[0]).abs() < 1e-12,
                "dest vel after set_units {} vs {}",
                vel0[0],
                vel1[0]
            );
            let mut edges1 = vec![0.0f64; 32];
            assert_eq!(
                rkrdb_h5md_edges(id, 1, edges1.as_mut_ptr(), edges1.len()),
                RKRDB_OK
            );
            assert!((edges0[0] - 15.3456).abs() < 1e-4, "edge a_x={}", edges0[0]);
            assert!(
                (edges0[0] - edges1[0]).abs() < 1e-12,
                "dest edges after set_units {} vs {}",
                edges0[0],
                edges1[0]
            );
            let mut times1 = [0.0f64; 8];
            let mut nt1 = 0u32;
            assert_eq!(
                rkrdb_h5md_times(id, 1, times1.as_mut_ptr(), times1.len(), &mut nt1),
                RKRDB_OK
            );
            assert_eq!(nt, nt1);
            assert!(
                (times0[0] - times1[0]).abs() < 1e-12,
                "dest time after set_units {} vs {}",
                times0[0],
                times1[0]
            );
            let mut timed = std::fs::read_to_string(fixture("tiny_cuh2.con")).unwrap();
            let mut tlines: Vec<String> = timed.lines().map(str::to_string).collect();
            tlines[1] = concat!(
                r#"{"con_spec_version":3,"time":12.5,"#,
                r#""units":{"length":"angstrom","energy":"eV","time":"fs"}}"#
            )
            .to_string();
            timed = tlines.join("\n");
            timed.push('\n');
            let ttext = CString::new(timed).unwrap();
            let tsrc = CString::new("memory").unwrap();
            let mut ntimed = 0u32;
            assert_eq!(
                rkrdb_append_trajectory_str(id, 2, ttext.as_ptr(), tsrc.as_ptr(), &mut ntimed),
                RKRDB_OK
            );
            let mut t0 = [0.0f64; 8];
            let mut nt0 = 0u32;
            assert_eq!(
                rkrdb_h5md_times(id, 2, t0.as_mut_ptr(), t0.len(), &mut nt0),
                RKRDB_OK
            );
            let natural = {
                let unit =
                    readcon_core::units::velocity_file_time_unit(3, &serde_json::Map::new(), None)
                        .unwrap();
                12.5 * readcon_core::units::unit_conversion_factor(&unit, "ps").unwrap()
            };
            assert!(
                (t0[0] - natural).abs() < 1e-9,
                "dest time natural->ps {}",
                t0[0]
            );
            let tunits =
                CString::new(r#"{"length":"angstrom","energy":"eV","time":"ps"}"#).unwrap();
            let mut nset2 = 0u32;
            assert_eq!(
                rkrdb_set_units(id, 2, tunits.as_ptr(), &mut nset2),
                RKRDB_OK
            );
            let mut t1 = [0.0f64; 8];
            let mut nt1t = 0u32;
            assert_eq!(
                rkrdb_h5md_times(id, 2, t1.as_mut_ptr(), t1.len(), &mut nt1t),
                RKRDB_OK
            );
            assert!(
                (t1[0] - t0[0]).abs() < 1e-12,
                "dest time after set_units time {}",
                t1[0]
            );
            assert_eq!(rkrdb_close(id), RKRDB_OK);
        }
    }

    fn assert_h5md_readers(id: usize, code: c_int) {
        let mut nf = 0u32;
        let mut na = 0u32;
        let mut nums = [0.0f64; 8];
        let mut z = [0i32; 4];
        unsafe {
            assert_eq!(rkrdb_h5md_shape(id, 1, &mut nf, &mut na), code);
            assert_eq!(
                rkrdb_h5md_positions(id, 1, nums.as_mut_ptr(), nums.len(), &mut nf, &mut na),
                code
            );
            assert_eq!(rkrdb_h5md_edges(id, 1, nums.as_mut_ptr(), nums.len()), code);
            assert_eq!(
                rkrdb_h5md_forces(id, 1, nums.as_mut_ptr(), nums.len()),
                code
            );
            assert_eq!(
                rkrdb_h5md_velocities(id, 1, nums.as_mut_ptr(), nums.len()),
                code
            );
            assert_eq!(
                rkrdb_h5md_times(id, 1, nums.as_mut_ptr(), nums.len(), &mut nf),
                code
            );
            assert_eq!(
                rkrdb_h5md_species(id, 1, z.as_mut_ptr(), z.len(), &mut na),
                code
            );
        }
    }

    #[test]
    fn c_h5md_keeps_error_detail_and_null_handle() {
        let mut nf = 0u32;
        let mut na = 0u32;
        unsafe {
            assert_eq!(
                rkrdb_h5md_shape(usize::MAX, 1, &mut nf, &mut na),
                RKRDB_NULL
            );
        }
        assert_h5md_readers(usize::MAX, RKRDB_NULL);

        let dir = tempfile::tempdir().unwrap();
        let path = CString::new(dir.path().to_str().unwrap()).unwrap();
        let mut lines: Vec<String> = std::fs::read_to_string(fixture("tiny_cuh2.con"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        lines[1] = concat!(
            r#"{"con_spec_version":3,"con_spec_minor":1,"time":12.5,"#,
            r#""units":{"length":"angstrom","energy":"eV"}}"#
        )
        .to_string();
        let mut text = lines.join("\n");
        text.push('\n');
        let ctext = CString::new(text).unwrap();
        let src = CString::new("v31-clock").unwrap();
        let mut id = 0usize;
        let mut n = 0u32;
        unsafe {
            assert_eq!(rkrdb_open(path.as_ptr(), &mut id), RKRDB_OK);
            assert_eq!(
                rkrdb_append_trajectory_str(id, 1, ctext.as_ptr(), src.as_ptr(), &mut n),
                RKRDB_OK
            );
        }
        let mut shape_frames = 0u32;
        let mut shape_atoms = 0u32;
        unsafe {
            assert_eq!(
                rkrdb_h5md_shape(id, 1, &mut shape_frames, &mut shape_atoms),
                RKRDB_OK
            );
        }
        assert_eq!(shape_frames, 1);
        let mut times = [0.0f64; 4];
        let mut nt = 0u32;
        unsafe {
            assert_eq!(
                rkrdb_h5md_times(id, 1, times.as_mut_ptr(), times.len(), &mut nt),
                RKRDB_OK
            );
        }
        let natural = {
            let unit =
                readcon_core::units::velocity_file_time_unit(3, &serde_json::Map::new(), None)
                    .unwrap();
            12.5 * readcon_core::units::unit_conversion_factor(&unit, "ps").unwrap()
        };
        assert!((times[0] - natural).abs() < 1e-9, "got {}", times[0]);

        let units = CString::new(r#"{"length":"nm","time":"ps"}"#).unwrap();
        let mut nset = 0u32;
        unsafe {
            assert_eq!(rkrdb_set_units(id, 1, units.as_ptr(), &mut nset), RKRDB_OK);
        }
        assert!(nset >= 1);
        let mut times_after = [0.0f64; 4];
        let mut nt_after = 0u32;
        unsafe {
            assert_eq!(
                rkrdb_h5md_times(
                    id,
                    1,
                    times_after.as_mut_ptr(),
                    times_after.len(),
                    &mut nt_after
                ),
                RKRDB_OK
            );
        }
        assert!((times_after[0] - natural).abs() < 1e-9);
        unsafe {
            assert_eq!(rkrdb_close(id), RKRDB_OK);
            assert_eq!(rkrdb_h5md_shape(id, 1, &mut nf, &mut na), RKRDB_NULL);
        }
        assert_h5md_readers(id, RKRDB_NULL);
    }

    fn c_text(id: usize, traj: u64, frame: u32) -> String {
        let mut buf = vec![0u8; 1 << 16];
        let n = unsafe {
            rkrdb_get_frame_text(
                id,
                traj,
                frame,
                buf.as_mut_ptr() as *mut std::os::raw::c_char,
                buf.len(),
            )
        };
        assert!(n > 0, "get_frame_text {n}");
        let bytes = &buf[..n as usize];
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn c_hash_hits(id: usize, text: &str) -> Option<(u64, u32)> {
        let mut digest = [0u8; 16];
        unsafe {
            assert_eq!(
                rkrdb_xxh3_128(text.as_ptr(), text.len(), digest.as_mut_ptr()),
                RKRDB_OK
            );
            assert_eq!(rkrdb_select_hash(id, digest.as_ptr()), RKRDB_OK);
            if rkrdb_result_count(id) == 0 {
                return None;
            }
            assert_eq!(rkrdb_result_count(id), 1);
            let mut traj = 0u64;
            let mut frame = 0u32;
            assert_eq!(rkrdb_result_key(id, 0, &mut traj, &mut frame), RKRDB_OK);
            Some((traj, frame))
        }
    }

    #[test]
    fn c_abi_extend_trajectory_keeps_source_text_and_generation() {
        let head = std::fs::read_to_string(fixture("highprec_a.con")).unwrap();
        let tail = std::fs::read_to_string(fixture("highprec_b.con")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let head_path = dir.path().join("a.con");
        let tail_path = dir.path().join("b.con");
        std::fs::write(&head_path, &head).unwrap();
        std::fs::write(&tail_path, &tail).unwrap();
        let corpus = dir.path().join("db");
        let open = |path: &std::path::Path| {
            let cpath = CString::new(path.to_str().unwrap()).unwrap();
            let mut id = 0usize;
            assert_eq!(unsafe { rkrdb_open(cpath.as_ptr(), &mut id) }, RKRDB_OK);
            id
        };
        let id = open(&corpus);
        let chead = CString::new(head_path.to_str().unwrap()).unwrap();
        let ctail = CString::new(tail_path.to_str().unwrap()).unwrap();
        let mut n = 0u32;
        unsafe {
            assert_eq!(
                rkrdb_append_trajectory(id, 1, chead.as_ptr(), &mut n),
                RKRDB_OK
            );
            assert_eq!(n, 1);
            assert_eq!(
                rkrdb_extend_trajectory(id, 1, ctail.as_ptr(), &mut n),
                RKRDB_OK
            );
            assert_eq!(n, 2);
            assert_eq!(rkrdb_close(id), RKRDB_OK);
        }
        let id = open(&corpus);
        assert_eq!(c_text(id, 1, 0), head);
        assert_eq!(c_text(id, 1, 1), tail);
        assert_eq!(c_hash_hits(id, &head), Some((1, 0)));
        assert_eq!(c_hash_hits(id, &tail), Some((1, 1)));
        let stored = unsafe { rkrdb_get_frame(id, 1, 1) };
        assert!(!stored.is_null());
        let stored = unsafe { Box::from_raw(stored as *mut readcon_core::types::ConFrame) };
        let source = {
            let mut it = readcon_core::iterators::ConFrameIterator::new(&tail);
            it.next().unwrap().unwrap()
        };
        assert_eq!(stored.header.boxl, source.header.boxl);
        assert_eq!(stored.header.masses_per_type, source.header.masses_per_type);
        assert_eq!(stored.x_at(0), source.x_at(0));
        assert_eq!(stored.x_at(1), source.x_at(1));
        unsafe {
            assert_eq!(rkrdb_close(id), RKRDB_OK);
        }
    }

    #[test]
    fn c_abi_six_decimal_text_stays_on_resume() {
        let original = std::fs::read_to_string(fixture("highprec_a.con")).unwrap();
        let parsed = {
            let mut it = readcon_core::iterators::ConFrameIterator::new(&original);
            it.next().unwrap().unwrap()
        };
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut w = readcon_core::writer::ConFrameWriter::with_float_format(
                &mut buf,
                readcon_core::writer::FloatFormat::DecimalPlaces(6),
            );
            w.write_frame(&parsed).unwrap();
        }
        let legacy = String::from_utf8(buf.into_inner()).unwrap();
        assert_ne!(legacy, original);
        let dir = tempfile::tempdir().unwrap();
        let corpus = dir.path().join("db");
        let cpath = CString::new(corpus.to_str().unwrap()).unwrap();
        let ctext = CString::new(legacy.clone()).unwrap();
        let mut id = 0usize;
        let mut n = 0u32;
        unsafe {
            assert_eq!(rkrdb_open(cpath.as_ptr(), &mut id), RKRDB_OK);
            assert_eq!(
                rkrdb_append_trajectory_str(id, 4, ctext.as_ptr(), std::ptr::null(), &mut n),
                RKRDB_OK
            );
            assert_eq!(rkrdb_close(id), RKRDB_OK);
            assert_eq!(rkrdb_open(cpath.as_ptr(), &mut id), RKRDB_OK);
        }
        assert_eq!(c_text(id, 4, 0), legacy);
        assert_eq!(c_hash_hits(id, &legacy), Some((4, 0)));
        assert_eq!(c_hash_hits(id, &original), None);
        let more = std::fs::read_to_string(fixture("highprec_b.con")).unwrap();
        let more_path = dir.path().join("b.con");
        std::fs::write(&more_path, &more).unwrap();
        let cmore = CString::new(more_path.to_str().unwrap()).unwrap();
        unsafe {
            assert_eq!(
                rkrdb_extend_trajectory(id, 4, cmore.as_ptr(), &mut n),
                RKRDB_OK
            );
            assert_eq!(n, 2);
        }
        assert_eq!(c_text(id, 4, 0), legacy);
        assert_eq!(c_text(id, 4, 1), more);
        unsafe {
            assert_eq!(rkrdb_close(id), RKRDB_OK);
        }
    }

    fn c_hash_con_text(text: &[u8]) -> Result<[u8; 16], c_int> {
        let mut digest = [0u8; 16];
        let st =
            unsafe { rkrdb_hash_con_text(text.as_ptr().cast(), text.len(), digest.as_mut_ptr()) };
        if st == RKRDB_OK {
            Ok(digest)
        } else {
            Err(st)
        }
    }

    #[test]
    fn c_abi_hash_con_text_matches_stored_hash_of_high_precision_file() {
        let head = std::fs::read_to_string(fixture("highprec_a.con")).unwrap();
        let tail = std::fs::read_to_string(fixture("highprec_b.con")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cpath = CString::new(dir.path().join("db").to_str().unwrap()).unwrap();
        let chead = CString::new(fixture("highprec_a.con").to_str().unwrap()).unwrap();
        let ctail = CString::new(fixture("highprec_b.con").to_str().unwrap()).unwrap();
        let mut id = 0usize;
        let mut n = 0u32;
        unsafe {
            assert_eq!(rkrdb_open(cpath.as_ptr(), &mut id), RKRDB_OK);
            assert_eq!(
                rkrdb_append_trajectory(id, 1, chead.as_ptr(), &mut n),
                RKRDB_OK
            );
            assert_eq!(
                rkrdb_extend_trajectory(id, 1, ctail.as_ptr(), &mut n),
                RKRDB_OK
            );
        }
        for (idx, text) in [(0u32, &head), (1, &tail)] {
            let mut stored = [0u8; 16];
            unsafe {
                assert_eq!(rkrdb_frame_hash(id, 1, idx, stored.as_mut_ptr()), RKRDB_OK);
            }
            let digest = c_hash_con_text(text.as_bytes()).unwrap();
            assert_eq!(digest, stored, "frame {idx}");
            unsafe {
                assert_eq!(rkrdb_select_hash(id, digest.as_ptr()), RKRDB_OK);
                assert_eq!(rkrdb_result_count(id), 1);
                let mut traj = 0u64;
                let mut frame = 0u32;
                assert_eq!(rkrdb_result_key(id, 0, &mut traj, &mut frame), RKRDB_OK);
                assert_eq!((traj, frame), (1, idx));
            }
        }
        let pair = format!("{head}{tail}");
        assert_eq!(
            c_hash_con_text(pair.as_bytes()),
            c_hash_con_text(head.as_bytes())
        );
        assert_eq!(c_hash_con_text(b""), Err(RKRDB_ERR));
        assert_eq!(c_hash_con_text(&[0xff, 0xfe]), Err(RKRDB_ERR));
        let mut digest = [0u8; 16];
        unsafe {
            assert_eq!(
                rkrdb_hash_con_text(ptr::null(), 0, digest.as_mut_ptr()),
                RKRDB_NULL
            );
            assert_eq!(
                rkrdb_hash_con_text(head.as_ptr().cast(), head.len(), ptr::null_mut()),
                RKRDB_NULL
            );
            assert_eq!(rkrdb_close(id), RKRDB_OK);
        }
    }
}
