## Cooked structure-of-arrays (SoA) tier (`RCSO` / `frames_soa`)

### Contract

RCSO is **non-authoritative**. CON text in `frames` is the sole authority for hash, dedup, join/split, `reindex`, and CON export. Cooked numerics in `frames_soa` are derived POD only; they never replace the text tier.

### Summary

`readcon-db` stores two tiers per frame key:

| Tier | LMDB DB | Role |
|----|----|----|
| Authority | `frames` | UTF-8 CON text (span at ingest when possible) |
| Optional numerics | `frames_soa` | RCSO v1 little-endian POD (positions $`N\times 3`$ `f64`, optional forces/velocities, and on a current cook the masses, constraints, cell, and symbol runs) |

**Default ingest does not cook.** Call `cook_frame` / `recook_all` / CLI `cook-frame` / `recook-all` (or `append_trajectory_path_cook(..., true)` in Rust) to populate RCSO. `delete_cooked_soa` drops only the cooked tier; CON text and indexes stay.

### Why the `.con` text is still required

RCSO is **not** fully equivalent to CON. A current cook appends masses, a constraint mask, the 3×3 cell, and symbol runs after the numeric columns so `read_arrays` can skip the parse. JSON metadata, section labels, and the exact on-disk bytes stay in `frames`. Those are required for xxHash3 dedup, symbol/formula indexes, `reindex`, join/split, and CON export. An older blob that only has positions and optional forces or velocities still decodes; `read_arrays` parses CON for the columns it lacks. Do **not** omit `frames` when cooked exists.

### Numeric hot path

`get_positions` / `get_forces` / `get_velocities` (Rust, Python, C `rkrdb_get_positions` / `rkrdb_get_forces` / `rkrdb_get_velocities`, CLI `positions`) prefer a **valid** RCSO blob and **skip CON parse** on a hit. Missing or corrupt cooked falls back to parsing CON text. Authority APIs (`frame_hash`, `find_by_hash`, `get_frame_text`, `reindex`, shard join) never read `frames_soa`.

`positions_f64` (Rust `ConCorpus::positions_f64`, Python `positions_f64`) also ignores `frames_soa`. It parses the CON text and returns every coordinate as contiguous row-major `f64` of length `3 * n`. A float64 row-major positions column is copied in one slice (`f64_rows3`). Any other column is read with `x_at` / `y_at` / `z_at`. Python returns a writable C-contiguous NumPy `(n, 3)` `float64` array.

`read_arrays` (Rust `ConCorpus::read_materialized` / `read_materialized_span`, Python `read_arrays(traj_id, frame_idx=None, index_min=None, index_max=None)`) returns the fair-read columns: positions, forces or `None`, velocities, masses, atomic numbers, constraints, the 3×3 cell, energy, frame index as a `u64`, pbc, and symbol runs. On a current cooked blob it does not parse CON. `index_min` / `index_max` are an inclusive span. `frame_idx` is the single-frame read.

### Language surfaces

| Surface | Cook / delete / has-valid | Positions / forces / velocities |
|----|----|----|
| Rust `ConCorpus` | full | full |
| Python `ConCorpus` | `cook_frame`, `delete_cooked_soa`, `has_valid_cooked_soa`, `recook_all` | `get_positions`, `get_forces`, `get_velocities`, `read_arrays`, `positions_f64` |
| C / C++ | `rkrdb_cook_frame`, `rkrdb_delete_cooked`, `rkrdb_has_valid_cooked`, `rkrdb_recook_all` | `rkrdb_get_positions`, `rkrdb_get_forces`, `rkrdb_get_velocities` |
| Fortran | `db_cook_frame`, `db_delete_cooked`, `db_has_valid_cooked`, `db_recook_all` | `db_get_positions`, `db_get_forces`, `db_get_velocities` |
| CLI | `cook-frame`, `delete-cooked`, `recook-all` | `positions` |

### See also

- Internal design notes: (engineer-facing; mirrors this contract)
- Architecture summary:
