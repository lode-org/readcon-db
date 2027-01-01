## Rust API

``` rust
use readcon_db::{ConCorpus, Select};

let db = ConCorpus::open("/tmp/corpus")?;
db.append_trajectory_path(1, "run.con")?;

let keys = db.select(
    &Select::new()
        .trajectory(1)
        .require_symbol("Cu")
        .natoms_range(1, 10_000)
        .limit(100),
)?;

let h = db.frame_hash(keys[0])?;
assert_eq!(db.find_by_hash(h)?, Some(keys[0]));

let text = db.get_frame_text(keys[0])?;
let frame = db.get_frame(keys[0])?; // ConFrame
```

Exact match:

``` rust
let sel = Select::new().exact_hash(h.to_bytes());
let hits = db.select(&sel)?;
```

The HTML build includes rustdoc for every public item at `rust/readcon_db/index.html` (`cargo doc --no-deps`). `Error` variants and `ContentHash::to_hex` are in that tree.

### Topology keys

Exact match stays xxHash3 on CON bytes. The coarser identity is the bonded graph up to relabelling from `seams fingerprint FILE --format json`.

``` rust
use readcon_db::{AnnotateTopologyOpts, ConCorpus, Select, TrajMeta};

db.annotate_topology(AnnotateTopologyOpts::new(3.0))?;
let hits = db.select(&Select::new().topo_key(hex))?;
let same = db.find_by_topology_path("perm.con")?;
let meta: TrajMeta = db.traj_meta(1)?.unwrap();
// meta.topo_cutoff / topo_graph / topo_hops / topo_method
```

| API | Role |
|----|----|
| `ConCorpus::annotate_topology` | Shells `seams fingerprint FILE --format json --cutoff C --graph G --hops H`. Resolves the binary from `--seams` / `SEAMS` / `PATH`. Default graph `cutoff`, hops 2. Cutoff required. Refuses a mixed method. |
| `ConCorpus::find_by_topology_path` / `find_by_topology_text` | Fingerprint a file (or CON text) with the recorded corpus params and look up `idx_topo`. Errors if nothing is annotated or if seams is missing. |
| `Select::topo_key` | Prefix-scan `idx_topo` (topology-key utf-8 |
| `TrajMeta` | Optional `topo_cutoff`, `topo_graph`, `topo_hops`, `topo_method` (serde default; old JSON still loads). Ingest/extend preserve these fields. |

CLI:

``` text
readcon-db annotate-topology <corpus_dir> --cutoff A [--graph G] [--hops N] [--seams PATH]
readcon-db select <corpus_dir> --topo-key HEX
readcon-db find-by-topology <corpus_dir> <file.con>
```

Missing seams: nonzero exit and a stderr message that names `seams fingerprint`. How-to: .

### Atom-id order

`frame_hash` stays the stored CON bytes. `index_canonical_identity` records a second hash, version 1, after reordering rows into increasing `atom_id`. `find_by_atom_order_path` returns each stored hit and the permutation from that stored order to the query.

``` text
readcon-db index-canonical <corpus_dir>
readcon-db find-by-atom-order <corpus_dir> <file.con>
```

How-to: .

``` rust
use readcon_db::{
    canonicalize_unit, join_drained_roots, ConCorpus, ShardedConCorpus,
};

let blob = db.pack_frames(&keys)?;
let a = db.collect_h5md(1)?;
db.append_trajectory_path_units(1, "run.con", Some(serde_json::json!({
    "length": "A", "energy": "ev", "time": "femtosecond"
})))?;
db.set_trajectory_units(1, serde_json::json!({"length": "nm", "energy": "eV"}))?;
let _ = canonicalize_unit("A")?;
ShardedConCorpus::drain_to(src, dest)?;
join_drained_roots(&[dest_a, dest_b], joined)?;
```

`extend_trajectory_str` and `extend_trajectory_path` keep the source spans. `append_trajectory_frames`, `extend_trajectory_frames` and a units-stamped path write with `FloatFormat::RoundTrip`. `append_trajectory_frames_with_float_format` and `extend_trajectory_frames_with_float_format` take the format. An older six-decimal row is not rewritten on open or on a later extend. A resume of the original spelling misses. A resume of the stored spelling hits when that text still parses.

`ConCorpus::hash_con_text` and `readcon-db hash-file <file.con>` hash the first frame's source span, the bytes `append_trajectory_str` and `extend_trajectory_str` store and hash. The text is not parsed and written back first, so a high-precision file gives the stored hash and `find_by_hash` finds its trajectory.

`set_trajectory_units` converts stored numbers. Below major 4 a time-label change does not rescale the clock or the velocities. Major 4 scales both by `units.time`, and a missing label is an error when the frame has a clock or velocities. `append_trajectory_path_units` and `extend_trajectory_path_units` stamp incoming frames. H5MD velocities are written as `Angstrom ps-1`. The clock and the velocities use `velocity_file_time_unit`: below major 4 that is `(amu*angstrom^2/eV)^0.5`, with or without `units.time`, and major 4 uses `units.time`. `H5mdCollectOpts.velocity_time_unit` is passed through and does not replace that unit.

`set_trajectory_metadata(traj_id, json!({...}))` stores one JSON object that describes a trajectory as a whole (`TrajMeta.metadata`), for example the summary of the run that produced it. Appends keep it. `trajectory_metadata(traj_id)` returns it, `None` when none was set, and `Error::MissingFrame` for `(traj_id, 0)` when the trajectory does not exist. A stored `TrajMeta` without the field reads as before.

### Cooked SoA (RCSO)

See . Tier is opt-in; the `.con` text remains authority. Bindings expose cook / delete / has-valid / positions / forces / velocities. `ConCorpus::positions_f64` returns one frame as contiguous row-major `f64` (`3 * n`). A float64 row-major positions column is copied in one slice. Any other column is read with `x_at` / `y_at` / `z_at`. The cooked blob is not read. `get_positions` still prefers that blob. `ConCorpus::read_materialized` and `read_materialized_span` return `MaterializedRead`. A current cooked blob supplies positions, forces, velocities, masses, numbers, constraints, the cell, symbol runs, and the frame index as a `u64` without a CON parse.
