# readcon-db

**Mmap-backed CON/convel corpus store** (LMDB via [Heed](https://github.com/meilisearch/heed)), **non-SQL selection**, **xxHash3-128 exact match**, and **Rust / C / C++ / Python / Fortran** bindings.

Part of the **readcon ecosystem** with [`readcon-core`](https://github.com/lode-org/readcon-core) (Python package **`readcon`**):

| Crate / package | Role | Docs |
|-----------------|------|------|
| **[readcon-core](https://github.com/lode-org/readcon-core)** / **`readcon`** | CON interchange (parse/write/spec v2–v4). **XYZ/PDB/GRO → `ConFrame` via chemfiles** (`read_chemfiles*`), not ASE. Optional `to_ase` only for calculators. | Core README, `docs/orgmode/` |
| **readcon-db** / **`readcon_db`** (this repo) | mmap CON corpus: indexes (natoms, symbols, **energy range**, **forces/velocities/energy flags**), multi-reader, dedup. Blobs are **CON text** decoded with readcon-core. | [docs](https://lode-org.github.io/readcon-db/docs/), [`docs/orgmode/explanation/design.org`](docs/orgmode/explanation/design.org) |

ASE is not on the CON or XYZ read path. Optional `to_ase` is calculator hand-off only.

## Install

```bash
cargo add readcon-db
cargo install readcon-db --locked   # CLI
pip install readcon-db             # module readcon_db (PyPI)
# C/C++: FetchContent / meson dependency('readcon-db') / pkg-config
# headers in include/ are shipped; cbindgen is not required
# Prebuilt C ABI (no cargo): readcon-db-clib-$VER-$target.tar.gz on the GitHub Release
```

Docs: <https://lode-org.github.io/readcon-db/> · crate: <https://crates.io/crates/readcon-db>

## Quick start (from source)

Outside Windows a source build also needs CMake: readcon-core links
zlib-ng, which `libz-ng-sys` builds with CMake.

```bash
git clone https://github.com/lode-org/readcon-db
cd readcon-db
cargo test --locked
cargo test --locked --features capi
cargo build --release                    # CLI readcon-db; no C symbols
cargo build --release --features capi   # libreadcon_db with the C ABI
```

Optional LODE sibling checkout (edit core + db together): clone both under the same parent, then create **untracked** `.cargo/config.toml` in `readcon-db`:

```toml
[patch.crates-io]
readcon-core = { path = "../readcon-core" }
```

Python extension from a checkout (`python/` + maturin):

```bash
pip install maturin
maturin develop --release --features python --manifest-path python/pyproject.toml
```

```rust
use readcon_db::{ConCorpus, Select};
let db = ConCorpus::open("/tmp/corpus")?;
db.append_trajectory_path(1, "run.con")?;
// XYZ in: use readcon-core chemfiles → ConFrame → append (see workflows)
let keys = db.select(
    &Select::new()
        .require_symbol("Cu")
        .require_forces()
        .exact_composition("Cu:2|H:2")
        .fmax_range(0.0, 1.0)
        .energy_range(-50.0, 0.0),
)?;
let h = db.frame_hash(keys[0])?;
```

```bash
./target/release/readcon-db ingest-dir /tmp/corpus /path/to/con_files
./target/release/readcon-db select /tmp/corpus --formula 'Cu:2|H:2' --require-forces \
    --fmax-max 1.0 --energy-min -50 --energy-max 0
./target/release/readcon-db reindex /tmp/corpus
./target/release/readcon-db dedup-export /tmp/corpus --symbol Cu -o subset.xyz  # only if a tool demands XYZ on disk
```

Foreign trajectories: **`readcon.read_chemfiles("traj.xyz")` → frames → ingest into readcon-db** (chemfiles-enabled build), not `ase.io.read`.

Python `append_trajectory_frames` commits 64 frames at a time. `get_frame` returns a `StoredFrame` (`atoms[i]` builds that atom only). Gzip and zstd files are read with `readcon.read_con`, then appended. Python `append_trajectory` and Rust `append_trajectory_path` read UTF-8 and do not decompress. `readcon-db` does not register an `ase.ioformats` entry point. Python `ArchiveReader(path)` opens an observation archive (`observations.rdb`) read-only and returns each stored frame as a `readcon.ConFrame` with its energy and JSON metadata ([`docs/orgmode/reference/python.org`](docs/orgmode/reference/python.org#observation-archives)). Guide: [`docs/orgmode/howto/streaming.org`](docs/orgmode/howto/streaming.org). Upgrade from 0.2.0: [`docs/orgmode/howto/migration.org`](docs/orgmode/howto/migration.org).

## Design

- **No SQL engine** — explicit indexes + in-process intersection, with **ASE.db-competitive screening fields** (mass, volume, PBC, reserved metadata, charge/magmom; see [design matrix](docs/orgmode/explanation/design.org)).
- **Decode via readcon-core** — CON semantics never fork.
- **Metadata indexes** — finite `energy` bins; flags for forces, velocities, energy presence.
- **xxHash3-128** on the CON text. A new `frames` value is `0xFD 0x01` plus one zstd level-1 frame of that UTF-8, written outside the LMDB transaction. An aligned run of 64 frames shares one `0xFD 0x03` zstd frame when that group is shorter than the per-frame values, and the other keys store a `0xFD 0x02` redirect. Untagged UTF-8 still reads as a 0.1.8 span. `readcon-db migrate` rewrites legacy values once and leaves an already packed value unchanged. `--no-compress` on `ingest`, `ingest-dir`, and `shard-ingest` stores the UTF-8. There is no dictionary. Both MPI ingest routes send the stored bytes. The hash is the decompressed text.
- **Many readers, one writer** (LMDB). Same-frame MPI: rank 0 of the
  **caller communicator** packs RCSO and `MPI_Bcast` on that handle
  (`include/readcon-db-mpi.h`, Python `bcast_packed_frame` /
  `bcast_packed_frames`). The library never `MPI_Init`s and never names
  the process-wide world communicator; LAMMPS / mpi4py pass the comm they
  already own.
- **H5MD interchange** — `export_h5md` / `collect_h5md` writes one
  `[T][N][3]` trajectory (CON stays authority). Engine dest is Å / ps /
  kJ mol^{-1} Angstrom^{-1}; velocity dest is `Angstrom ps-1`.
  Velocities and the simulation clock use
  `readcon_core::units::velocity_file_time_unit`. Below major 4 that unit
  is the natural unit `(amu*angstrom^2/eV)^0.5`, whether or not
  `units.time` is present. Major 4 uses `units.time`. A missing major-4
  label is an error when the frame has a clock or velocities.
  `--velocity-time-unit`, Rust `H5mdCollectOpts`, the Python
  `velocity_time_unit` argument, and C `rkrdb_set_velocity_time_unit`
  are passed through to that function. They do not replace the unit it
  assigns. Below major 4 they are ignored. At major 4 a different unit
  is an error.
- **Node-local drain/join** — `shard-ingest` then `drain` to a unique
  dest (`data.mdb` only, refuse overwrite), then `join-drained`.
  `compact-join` joins one sharded root (`open_existing`). Campaign
  ops: [`docs/orgmode/howto/campaign.org`](docs/orgmode/howto/campaign.org).

Full ABI table, logo, Sphinx docs, and site: see `docs/`, `website/`, `assets/logo/`, `CHANGELOG.md`. Fortran module notes: `fortran/README.md`, `fortran/ReadConDb/`.

## Fair bulk read versus ASE

`examples/benchmarks/fair_ase_protocol.py` times a warm full read of one
100,000-atom frame. The arms are `read_arrays`, `positions_f64`, and ASE.
They run serially. Each round samples every arm, and the arm that leads
the round rotates. One warmup of each arm is discarded. The handles stay
open. `n` is 12. The median is type 7. A read shorter than 50 ms is
repeated until the timed spans cover 50 ms, and each sample is the mean
of those repeats. The 99% interval is a
100,000-draw bootstrap of that median, seed `20261205`.

```bash
cargo build --release --locked --features python
RAYON_NUM_THREADS=1 OMP_NUM_THREADS=1 OPENBLAS_NUM_THREADS=1 \
  MKL_NUM_THREADS=1 NUMEXPR_NUM_THREADS=1 \
  python examples/benchmarks/fair_ase_protocol.py --atoms 100000 --n 12
```

The script stores the CON text, runs the same recook as
`readcon-db recook-all <corpus>`, and prints `recooked N frames`.
`READCON_BULK_PATH` selects `read_arrays` or `positions_f64` when a caller
does not name the arm. A small run is `--smoke` (8 atoms, `n` 2).

## Questions and bug reports

Ask questions and report bugs on the [GitHub issue tracker](https://github.com/lode-org/readcon-db/issues).
Report a security problem by email instead, as [`SECURITY.md`](SECURITY.md) describes.

## License

MIT

## Cooked SoA tier

Optional RCSO numerics in `frames_soa` (opt-in cook). Ingest and `migrate` do not cook. RCSO is
non-authoritative: CON text in `frames` is the sole authority for hash,
dedup, join/split, and reindex. User doc:
[`docs/orgmode/cooked-soa.org`](docs/orgmode/cooked-soa.org).
