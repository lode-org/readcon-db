# Changelog

## [Unreleased]

### Breaking changes

- Take unit spellings from readcon-core. `u`, `Da` and `dalton` are stored as `u` (before: `amu`), with the same value. A frame stamped with one of these units, or with `MeV`, gets a content hash and a canonical identity that differ from those 0.4.1 gave it, so a search for the new frame does not find one stored by 0.4.1. Stamp `amu` to keep the hashes of 0.4.1.
- `canonicalize_unit` returns `(u*Å^2/eV)^0.5` for both standard spellings of the natural time unit, `(u*Å^2/eV)^0.5` and `(amu*angstrom^2/eV)^0.5` (before: a spaced form with `amu`), and `angstrom` for `Å` (before: `Å`). The stored labels of these do not change.
- The natural time unit is no longer recognised when it is stamped as `(M*L^2/E)^0.5`, with or without spaces, where `M` is `u`, `Da` or `dalton`, `L` is `A`, `Å`, `å`, `angstrom` or `Angstrom`, and `E` is `eV` or `ev`. The one exception is `(u*Å^2/eV)^0.5`, which keeps its standard label. The other 29 combinations, such as `(u*angstrom^2/eV)^0.5` and `(Da*Å^2/eV)^0.5`, are stored as `(u * angstrom^2 / eV) ^0.5` (before: a standard spelling), with the same value, another content hash and another canonical identity. On a CON major 4 frame stored this way that has velocities or a clock, H5MD export refuses a `velocity_time_unit` in either standard spelling. Pass a standard spelling when stamping units. `set_units` with one restores the standard label on a frame already stored this way.

### Bug Fixes

- Keep `MeV` as `MeV`. It was stored as `meV`, so energies and forces appended with units in `MeV` read 1e9 times too small. Rows already stored this way are not repaired, and `set_units` converts from the wrong label. Ingest the source files again, with `units`, into a new corpus. `set_units` to `MeV` converted the numbers to `meV` (now: to `MeV`), so rows converted that way are correct.
- Accept `a0` as a unit label. It was rewritten to `angstrom0`, which append and `set_units` refused.

## [0.4.1] - 2026-12-25

### Changed

- Require Rust 1.91.1 (before: 1.88). The CI, Meson and release toolchains use 1.91.1. The cxx packager uses 1.88.0, because a later cargo changes the slim cxx archive digest.

### Bug Fixes

- Replace production `unwrap` and `expect` calls with explicit error handling and resolve shard borrow conflict.
- Document C ABI safety contracts in `src/ffi.rs` and fix clippy lints in `src/corpus.rs` and `src/bin/readcon-db.rs`.

### Build system

- Update `pyo3` to 0.29 and refresh workspace lockfiles (`Cargo.lock`, `pixi.lock`).
- Adopt canonical `meson_cargo_build` helper and shared dependency and lint rules.

### CI

- Pin shared stackhands workflows to `v0.1.0` and follow shared policy checks.

## [0.4.0] - 2026-12-23

### Breaking changes

- Require readcon-core 0.27.3 or a newer 0.27 release (before: exactly 0.26.0). `ConFrame` and `FrameHeader` are part of the Rust interface, so a caller moves to readcon-core 0.27 with this release. The requirement admits patch releases, so a program that links other users of readcon-core gets one copy of it.
- Require `readcon>=0.27.3,<0.28` in the Python package (before: `>=0.26,<0.27`).
- Stamp a frame built in a program at CON major 4 with `con_spec_patch` 6 (before: 4). The stamp is part of the stored text, so the content hash and the canonical identity of such a frame differ from those 0.3.2 gave it, and a search for the new frame does not find one stored by 0.3.2. A frame read from CON text keeps its text and its hashes.
- Refuse a frame at CON major 4 that names no `units.time` when only an atom after the first carries a velocity, as when the first one does. Such a frame was stored without its velocities.

### Bug Fixes

- Store and export a velocity, force, energy, charge, spin or magnetic moment that only an atom after the first carries. The frame was written without that section.

### Refactoring

- Write extended XYZ with the writer of readcon-core instead of a copy of it. `write_frame_extxyz` and `write_frames_extxyz` keep their names and the bytes they write.

## [0.3.2] - 2026-12-17

### Features

- Read cooked frame columns with `read_arrays`.
- Add a contiguous `f64` positions read for one frame.
- Time warm `read_arrays` against ASE.

### Bug Fixes

- Keep the hash index when units change on a duplicated frame.
- Keep a repeated symbol's type groups apart.
- Return an empty mass column for a zero-atom frame.
- Reject a cooked blob that does not end on its extended block.
- Drop a discarded forces buffer on a mixed `read_materialized` and format test.
- Compare `frame_index_set` even when energy is absent.
- Reject unexpected energy and length mismatches in `check_materialized`.

### Build system

- Require readcon 0.26 in the Python package.

## [0.3.1] - 2026-12-08

### Documentation

- Removed `myst-parser` from Org-mode Sphinx build.

### CI

- Synchronized `readcon-core` lockstep pin (`=0.26.0`) and updated GitHub Actions artifact pins.
## v0.3.0 - 2026-12-03
#### Features
- store one caller-defined JSON object with a trajectory: `set_trajectory_metadata` and `trajectory_metadata` in Rust, C, C++ and Python
#### Build system
- require readcon-core 0.25.0
#### Bug Fixes
- store CON major 4 frames
- below major 4, the clock and the velocities use the natural time unit from `velocity_file_time_unit`; major 4 uses `units.time`
- a pre-3.1 clock keeps the caller's spec and is not scaled; a v3.1 clock is reconciled with or without velocities
#### Tests
- round-trip CON major 4 fixtures and keep a major 3 ingest

## v0.2.5 - 2026-11-28
#### Features
- (**python**) expose the observation archive writer - (791f832) - *HaoZeke*
- (**python**) read observation archives as readcon frames - (f5b0290) - *HaoZeke*
- append CON text onto a live trajectory - (8845e31) - *HaoZeke*
#### Bug Fixes
- (**corpus**) report a failed key scan instead of truncating it - (8d1becf) - *HaoZeke*
- (**python**) label a v3.1 clock and its velocities together - (3adeaca) - *HaoZeke*
#### Documentation
- (**python**) document reading observation archives - (ca678db) - *HaoZeke*
- date the citation release with the v0.2.4 tag - (da2940f) - *HaoZeke*
#### Tests
- (**python**) compare a written archive with the C ABI text path - (a132632) - *HaoZeke*
- (**python**) cover archive reads, writes and a real archive - (84dd0b9) - *HaoZeke*
- pin the claim expiry margin test to its clock - (b4afa8d) - *HaoZeke*
#### Build system
- (**python**) depend on readcon 0.23 - (84cef59) - *HaoZeke*
#### CI
- run the Python test suite against a built wheel - (3ce9432) - *HaoZeke*

## v0.2.4 - 2026-11-25
#### Features
- expose hash_con_text to c, fortran and python - (6704042) - *HaoZeke*
#### Bug Fixes
- free a parsed frame in this library - (c6db980) - *HaoZeke*
- compile mimalloc with local-dynamic tls - (f9c24f9) - *HaoZeke*
- hash con text over the stored source span - (7d45827) - *HaoZeke*
- rescale frame units through the column arrays - (73de882) - *HaoZeke*
- keep source spans in extend_trajectory_str - (de86b9c) - *HaoZeke*
- compile the C ABI only with the capi feature - (05bf53f) - *HaoZeke*
#### Documentation
- say that a source build needs cmake outside windows - (b7a45bb) - *HaoZeke*
- record resume of six-decimal extend frames - (fbcc627) - *HaoZeke*
- say that the C ABI needs the capi feature - (2d1ce76) - *HaoZeke*
#### Tests
- reject static tls on the linux cdylibs - (344ae77) - *HaoZeke*
- record that con major-4 files are refused at ingest - (eb12d0b) - *HaoZeke*
- cover extend text identity and six-decimal resumes - (6daef42) - *HaoZeke*
- build each capi_symbols feature set in its own target dir - (c03b56d) - *HaoZeke*
- pin rkrdb_ exports to the capi feature - (7024018) - *HaoZeke*
#### Build system
- require readcon-core 0.23.2 - (98a127d) - *HaoZeke*
- always enable the capi feature for C ABI builds - (98df81b) - *HaoZeke*
#### Refactoring
- name FloatFormat::RoundTrip for in-memory frames - (11ac25f) - *HaoZeke*
#### Style
- taplo-format Cargo.toml - (c153759) - *HaoZeke*

## v0.2.3 - 2026-11-19
#### Bug Fixes
- join and split preserve catalog records and work claims across shards

## v0.2.2 - 2026-11-19
#### Features
- (**python**) add insert_catalog_record and list_catalog_records - (218ff19) - *HaoZeke*
- (**catalog**) finalize catalog records and leased claims; dumps and shard rebuilds keep catalog rows, and claim errors subclass RuntimeError - (218ff19) - *HaoZeke*
- (**catalog**) take the claim lease clock from the corpus - (ee80d62) - *HaoZeke*
- (**identity**) opt-in canonical hash for frames that differ by atom-id order - (34c88b8) - *HaoZeke*
#### Bug Fixes
- (**ci**) retry the MPICH deb download after a launchpad 503 - (da7d307) - *HaoZeke*
- (**docs**) write the rustdoc root page help and settings link to - (3f91bee) - *HaoZeke*
- (**docs**) fetch crates before the docs rustdoc build - (ff3a169) - *HaoZeke*
#### Documentation
- link the canonical identity note to reorder_like - (39ee7bb) - *HaoZeke*
#### Tests
- pin the lease window with a hand-advanced clock - (07ecd24) - *HaoZeke*
#### Build system
- (**reader**) require readcon-core 0.21.0 for atom-id correspondence

## v0.2.1 - 2026-11-11
#### Bug Fixes
- stream corpus append and parse one stored frame - (623ff00) - *HaoZeke*
#### Documentation
- document streaming append and publish the API reference - (e43f6f8) - *HaoZeke*
- rebuild the tutorial on recorded output and fix stale install, C, and link defects (#26) - (9cf3abf) - *HaoZeke*

## v0.2.0 - 2026-10-15
#### Features
- (**frames**) store CON text as a tagged zstd frame - (838df21) - *HaoZeke*
- (**mpi**) scatter read helper and collective XYZ export - (b1c9c4d) - *HaoZeke*
- (**mpi**) sharded multi-writer ingest and canonical dump checks - (7891ce2) - *HaoZeke*
- (**mpi**) parallel ingest with hash-only dedup exchange - (d978427) - *HaoZeke*
#### Bug Fixes
- (**bench**) pass the first traj id to mpi_ingest_check - (4095660) - *HaoZeke*
- (**ci**) fresh directory and traj ids per ingest check - (b3552aa) - *HaoZeke*
- (**ci**) isolate each MPICH ingest check - (4b9fd3e) - *HaoZeke*
- (**ci**) install the MPICH build that Hydra can launch - (68ce3d6) - *HaoZeke*
- (**frames**) group 64 CON frames when the zstd run is shorter - (75248ba) - *HaoZeke*
- (**h5md**) convert velocities with the declared time unit (#15) - (1a1a8a5) - *HaoZeke*
- (**lmdb**) retry serial writes after growing a full map - (20c8076) - *HaoZeke*
- (**lmdb**) configurable map size sized from MPI ingest input - (c651ccd) - *HaoZeke*
- (**reader**) preserve optional fields through atom accessors - (f1be53e) - *HaoZeke*
- (**reader**) retain blank preambles in adjacent CON frames - (d19b265) - *HaoZeke*
#### Performance
- (**lmdb**) grow the map before a write and stop copying MPI blobs - (f0eacc5) - *HaoZeke*
#### Documentation
- (**mpi**) ingest benchmark harness and MPI how-to - (7e88ef5) - *HaoZeke*
#### Build system
- (**reader**) require the published 0.17.1 release - (c34dc55) - *HaoZeke*
- (**reader**) lock the current CON parser dependency - (ac6e1f2) - *HaoZeke*
- (**release**) synchronize package versions through cog - (4203e5c) - *HaoZeke*
#### CI
- (**docs**) install the Org exporter for Pages - (3634462) - *HaoZeke*
#### Chores
- (**version**) v0.2.0 - (dbf0f52) - *HaoZeke*
#### Style
- (**bench**) format gen_con.py with ruff - (4af4f83) - *HaoZeke*

## v0.1.8 - 2026-10-09

### Fixed

- Use the published readcon-core 0.16.1 writer for exact numeric round trips.
- Verify the packaged crate against registry dependencies in CI.

## v0.1.7 - 2026-10-09

### Fixed

- Keep shared libraries out of Meson static consumers' archive members.
- Propagate shared runtime directories through the Meson dependency.

### Added

- Export an ABI stamp and compatibility check through the C header.

## v0.1.6 - 2026-09-02
#### Benchmarks
- (**cpc**) restamp the fair campaign freeze with host and commit - (4a85c51) - *HaoZeke*
- (**cpc**) stamp host, date, and commit on the fair campaign JSON - (fdd5697) - *HaoZeke*
#### Features
- add topology-key secondary index - (0963b8d) - *HaoZeke*
#### Bug Fixes
- (**docs**) keep the hero snippet on one raw-html line - (94de5d9) - *HaoZeke*
- annotate TrajMeta in commit_prepared - (e7f209e) - *HaoZeke*
#### Documentation
- document topology keys and the kinetic ART catalogue test - (79c8542) - *HaoZeke*
- drop the CPC positioning page from the public site - (84bc2b1) - *HaoZeke*
- restore sibling docs sites in Ecosystem - (d4376cf) - *HaoZeke*
- Ecosystem is only the sibling docs site - (face455) - *HaoZeke*
- Ecosystem nav lists docs sites only - (1964885) - *HaoZeke*
- switch Pages to Shibuya with Diátaxis pages like core - (c944f98) - *HaoZeke*
- drop the second-crate card copy from the landing - (9b24526) - *HaoZeke*
- export the landing from org and point Docs at /docs/ - (c32f07c) - *HaoZeke*
#### Tests
- break the Cu-Cu cutoff bond in the topology identity check - (2b2bee4) - *HaoZeke*
#### Style
- (**lychee**) apply taplo format - (98016d2) - *HaoZeke*



## v0.1.5 - 2026-08-24
#### Features
- (**abi**) rkrdb_get_frame returns a parsed ConFrame - (3802c6f) - *HaoZeke*
- (**archive**) appended counter distinct from committed - (2db2a34) - *HaoZeke*
- (**archive**) async fixed-composition observation ledger with C ABI - (384c95b) - *HaoZeke*
- (**bindings**) ingest CON text and frames without a temp file - (030d5ce) - *HaoZeke*
- (**bindings**) ingest CON text and frames without a temp file - (c25da0c) - *HaoZeke*
- (**capi**) rkrdb_extend_trajectory creates or appends frames - (c865a19) - *HaoZeke*
- prebuilt libreadcon_db C ABI and campaign ops runbook - (6640266) - *HaoZeke*
- export Fortran rkrdb_not_found next to ok/err - (b8b25ae) - *HaoZeke*
- Fortran get_positions and get_forces next to velocities - (1f8bf9b) - *HaoZeke*
- H5MD species C collect and test velocity/force getters - (f3a15dc) - *HaoZeke*
- H5MD velocities; extend-units tests; C++ frame_units - (72d7898) - *HaoZeke*
- Fortran db_extend and db_extend_units - (d68a265) - *HaoZeke*
- C++ and Fortran h5md_shape and h5md_positions - (7dd2cc7) - *HaoZeke*
- C h5md_shape and [T][N][3] positions from collect_h5md - (b8a2b52) - *HaoZeke*
- Fortran db_h5md_times and db_append_units on the public module - (4597380) - *HaoZeke*
- C collect_h5md times; use header.timestep for dest ps - (759786c) - *HaoZeke*
- stamp caller units from the C, C++, and Fortran ABI - (47ca812) - *HaoZeke*
- stamp caller units into CON metadata as canonical names - (d44bf20) - *HaoZeke*
- batched RCSO pack, H5MD export, and shard drain - (2444895) - *HaoZeke*
- MPI Bcast on the caller sub-communicator - (2014d60) - *HaoZeke*
- read-only corpus open and RCSO pack for MPI_Bcast - (0345946) - *HaoZeke*
#### Bug Fixes
- (**cxx**) write the wrapdb wrap only for the slim tarball - (f71d189) - *HaoZeke*
- (**drain**) make dest_man copy test hook thread-local - (a967240) - *HaoZeke*
- (**drain**) dest_was_new rollback covers dest_man copy and parse - (e001158) - *HaoZeke*
- (**rcsb**) name the batch envelope in decode_batch errors - (7f559f9) - *HaoZeke*
- dest_was_new drain rollback; dest force after set_units - (874596d) - *HaoZeke*
- dest xyz on T>1 collect and join; dest force after set_units - (fe4ee84) - *HaoZeke*
- drain rolls back failed dest; dest xyz on item 1 - (8823654) - *HaoZeke*
- collect_h5md prefers stored RCSO; leftover pack tests - (637292e) - *HaoZeke*
- drop leftover 1 MiB pack caps; size-query examples - (1955119) - *HaoZeke*
- pack_frame size query; bcast no 1 MiB cap - (286663d) - *HaoZeke*
- pack_frames unpack; readonly export; 1-frame MPI batch - (fb0ed3d) - *HaoZeke*
- sharded select/join are readonly; shard-ingest routes first - (77c8d7f) - *HaoZeke*
- rollback join dest; docs dest refuse; CLI compact-join - (e2b9737) - *HaoZeke*
- unlink extxyz dest; no mint on empty shard or CLI - (10aaa05) - *HaoZeke*
- join preview is per-traj; extxyz dest/pbc/lattice - (eaa6cf4) - *HaoZeke*
- refuse dest mutation; 17-digit set_units; H5MD dest checks - (b362d3e) - *HaoZeke*
- compact-join open_existing; none boundary; dest positions - (8ce6d48) - *HaoZeke*
- join-drained requires shards.json before dest create - (52b12b2) - *HaoZeke*
- drain refuse before shards.json; velocity has-flag - (c72573f) - *HaoZeke*
- MDA velocity unit Angstrom ps-1; close H5MD File; get_velocities - (53ccc20) - *HaoZeke*
- drop stale indexes on set_units; stamp units on ingest_directory - (7c27388) - *HaoZeke*
- ingest-dir units, named dest-refuse test, Fortran batch pack - (8e67552) - *HaoZeke*
- write H5MD physical unit attrs as strings MDA can index - (8f37004) - *HaoZeke*
- CON time default fs; set_units converts; stamp units on extend/CLI - (e2a8f2d) - *HaoZeke*
- store H5MD string attrs as fixed-width Unicode for MDA - (0a600f5) - *HaoZeke*
- write H5MD unit attrs as fixed utf-8 so MDA can read them - (c537919) - *HaoZeke*
- BARMA-4 nits for unit attrs, force scale, and docs - (c480263) - *HaoZeke*
- H5MD engine units are always Angstrom, ps, kJ/mol/A - (e138152) - *HaoZeke*
- H5MD force scale via SI unit_conversion_factor - (2749926) - *HaoZeke*
- convert H5MD units with core unit_conversion_factor - (bd92d3e) - *HaoZeke*
- FrameHeader type name for readcon-core 0.14 - (bcb2ff1) - *HaoZeke*
- BARMA-3 nits for H5MD, join overwrite, and docs - (84b5561) - *HaoZeke*
- H5MD time and MDA force units; join-drained overlapping shards - (fa63d61) - *HaoZeke*
- H5MD 1.1 collector with units, CON pbc, and force pad - (b2f6810) - *HaoZeke*
- heed 0.21 copy_to_file takes a path - (60927e9) - *HaoZeke*
- snapshot via heed copy_to_file - (811602f) - *HaoZeke*
- H5MD 1.1 interchange and compact shard drain - (d482bd2) - *HaoZeke*
- H5MD export PyO3 dataset kwargs lifetime - (e6ee917) - *HaoZeke*
#### Documentation
- (**brand**) stacked CON frame, pair with readcon-core - (2e978bf) - *HaoZeke*
- (**cpc**) position companion store and freeze fair campaign table - (f10e294) - *HaoZeke*
- add SECURITY, CONTRIBUTING, and Code of Conduct - (d140038) - *HaoZeke*
- publish objects.inv at the site root - (0d91bf4) - *HaoZeke*
- chemfiles skip/nth and line-2 units on ingest path - (95ab97f) - *HaoZeke*
- workflows drain comment says join-drained - (7b30cf2) - *HaoZeke*
#### Tests
- (**ci**) gate language-package versions and the core pin - (92bcfdc) - *HaoZeke*
- (**clib**) unpack gate requires the campaign CLI - (8f2ec29) - *HaoZeke*
- (**cooked**) valid RCSO must skip CON parse on getters - (ce1c7b2) - *HaoZeke*
- (**drain**) dest leftover dest_man copy dest_was_new dest - (3693da2) - *HaoZeke*
- (**drain**) register dest_was_new rollback cases as tests - (88f3456) - *HaoZeke*
- (**h5md**) C dest time 0.0125 after set_units time - (a9f8b7e) - *HaoZeke*
- (**h5md**) dest vel, time, edges, and force stay after set_units - (49aff10) - *HaoZeke*
- (**h5md**) dest time after set_units stays 0.0125 ps - (47f4016) - *HaoZeke*
- lock CON authority for cooked SoA in CI - (53683ff) - *HaoZeke*
- dest-A positions, ingest_directory units, i*timestep on H5MD - (29f5674) - *HaoZeke*
- compare H5MD unit attrs after decoding fixed ASCII - (ecfeb08) - *HaoZeke*
- MDA H5MDReader convert_units with fixed-ASCII unit attrs - (584ee00) - *HaoZeke*
- decode fixed-ASCII H5MD attrs in export checks - (9bc1ae3) - *HaoZeke*
- H5MD export matches on CON fallback and after RCSO cook - (33894d2) - *HaoZeke*
- drain dest reopens and compact-join matches membership - (be8ee32) - *HaoZeke*
- assert compact drain dest stays far below the 2 GiB map - (bcd120f) - *HaoZeke*
#### CI
- (**docs**) gate the CPC fair-campaign freeze - (ed349ea) - *HaoZeke*
- (**docs**) lock Sphinx toolchain with pixi - (6bbd0ae) - *HaoZeke*
#### Chores
- (**deps**) pin readcon-core to 0.14.7 - (1646f26) - *HaoZeke*
#### Style
- (**h5md**) rename dest-force binding that codespell flags - (ebeb5da) - *HaoZeke*
- apply prek format and ignore codespell fo - (cf19430) - *HaoZeke*
- drop unused FrameKey import in collect_h5md - (3765955) - *HaoZeke*

- - -
## v0.1.4 - 2026-08-15
#### Maintenance
- bump to v0.1.4 - (a31f192) - *HaoZeke*
#### Bug Fixes
- (**ci**) rename wheel workflow to python-wheels.yml - (c126648) - *HaoZeke*
- (**python**) ship README metadata so twine --strict accepts the sdist - (c376665) - *HaoZeke*

- - -

## v0.1.3 - 2026-08-15
#### Buildsystem
- add prek, cog, lychee, and docs CI - (5153f0a) - *HaoZeke*
#### Documentation
- (**bench**) refresh fair campaign provenance from re-run - (4bef664) - *HaoZeke*
- add the release checklist and lock Sphinx to 0.1.3 - (d4234e4) - *HaoZeke*
- CMake FetchContent, Meson wrap, and shipped C header - (4c56bca) - *HaoZeke*
#### Maintenance
- bump to v0.1.3 - (5a31bca) - *HaoZeke*
- bump to v0.1.3 - (cee1efb) - *HaoZeke*
#### Features
- (**cxx**) CMake FetchContent and Meson wrap without cbindgen - (72c6be4) - *HaoZeke*
- (**dist**) cxx source tarball, wrapdb wrap, and cargo-c metadata - (3cd0671) - *HaoZeke*
#### Bug Fixes
- (**ci**) build wheels on native runners like featomic - (e2d5f4c) - *HaoZeke*
- (**ci**) stop applying Linux bfd RUSTFLAGS on macOS wheels - (4f733ba) - *HaoZeke*
- (**ci**) drop large-file-auditor from lint - (3f93e96) - *HaoZeke*
- (**ci**) check cog from the latest tag and emit -L in the meson .pc - (ca9104e) - *HaoZeke*
- (**ci**) make prek.toml taplo-safe - (81c92d0) - *HaoZeke*
- (**ci**) run maturin from python/ for wheels workflow - (892135c) - *HaoZeke*
- (**ci**) depend on readcon-core from crates.io only - (d5c7a70) - *HaoZeke*
- (**cmake**) pass --lib to cargo rustc for the C ABI - (73268ec) - *HaoZeke*
- (**cxx**) C-only CMake, slim/vendor tarballs, dual-link docs - (4e04496) - *HaoZeke*
- (**meson**) rename cargo_features; rust_features is reserved - (a7c9d6c) - *HaoZeke*
#### Tests
- (**hpc**) multi-shard writers match single-env select baseline - (59de66b) - *HaoZeke*
- vendor CON fixtures so CI does not need sibling core - (9e7e873) - *HaoZeke*
#### CI
- (**cxx**) do not fail the job if cbindgen happens to be on PATH - (46b165d) - *HaoZeke*
- gate on cargo test/clippy/docs only - (c00d02e) - *HaoZeke*
- maturin develop smoke in venv - (f8a1b87) - *HaoZeke*
- stabilize clippy and maturin smoke job - (de88660) - *HaoZeke*
#### Chores
- (**fortran**) lock fpm package version to 0.1.2 - (714fbca) - *HaoZeke*
#### Style
- apply prek whitespace, ruff, and taplo - (41b6467) - *HaoZeke*

- - -

## v0.1.2 - 2026-06-28
#### Releases
- (**0.1.2**) CI, install docs, homepage metadata - (3bdc013) - *HaoZeke*

- - -

## v0.1.1 - 2026-06-28
#### Benchmarks
- CON-native insert/extract/concurrency vs ASE.db - (ea456e2) - *HaoZeke*
#### Maintenance
- (**db**) bump to 0.1.1 (cooked SoA tier) - (b8a9dd6) - *HaoZeke*
#### Features
- (**bench**) fair ASE.db vs readcon-db campaign on shared CON ladder - (c41e333) - *HaoZeke*
- (**db**) wire cooked SoA through C/Python/CLI/Fortran and org docs - (7bee032) - *HaoZeke*
- (**db**) optional cooked SoA tier beside authoritative CON text - (852788a) - *HaoZeke*
- (**db**) reversible shard join/split compaction and analysis exports - (9e79f03) - *HaoZeke*
- (**db**) sharded corpus for HPC multi-writer ingest - (91ca0d1) - *HaoZeke*
- (**db**) LMDB multi-process reader slots and embedded SOTA docs - (6e5ac43) - *HaoZeke*
- (**db**) ASE.db-competitive screening fields (mass, volume, PBC, meta) - (84c2a46) - *HaoZeke*
- (**db**) composition, fmax indexes, reindex, and in-memory append - (65558da) - *HaoZeke*
- (**db**) energy and section indexes across Select stack - (1d28100) - *HaoZeke*
- (**ffi**) rkrdb_frame_formula and language bindings for projection - (cee1e59) - *HaoZeke*
#### Bug Fixes
- (**bench**) require nonzero payload checksum on fair extract - (eea0499) - *HaoZeke*
- (**bench**) mass/volume select parity; no ASE energy full-scan fallback - (308fa26) - *HaoZeke*
- (**bench**) fair campaign multi-reader uses shared handles - (8d8ad5d) - *HaoZeke*
- (**cli**) compaction usage and temp join for extxyz export - (bd45e55) - *HaoZeke*
- (**db**) AtomDatum x/y/z and force/velocity for cooked SoA - (74b2bc0) - *HaoZeke*
- (**db**) precompute index keys entirely outside write_txn - (acc21b7) - *HaoZeke*
- (**db**) prepare ingest outside exclusive write_txn - (fadeb91) - *HaoZeke*
- (**db**) materialize CON blobs in touch_trajectory_blobs - (4c7bd64) - *HaoZeke*
- (**db**) CLI timestep/neb-band filters and select tests - (944fa4d) - *HaoZeke*
- (**python**) PyO3 0.28 bindings; honest ASE CON vs readcon positioning in docs - (8959812) - *HaoZeke*
#### Performance
- (**db**) batch trajectory touch and smallest-first select intersect - (f885d45) - *HaoZeke*
- (**ingest**) store original CON spans; no re-serialize on hot path - (3357f8e) - *HaoZeke*
#### Documentation
- (**a11y**) wordmark and logo accent meet AA on light canvas - (0ee6eb0) - *HaoZeke*
- (**a11y**) improve logo stroke and dark brand contrast - (b2739d9) - *HaoZeke*
- (**db**) RCSO not fully equivalent; harden numeric fast path - (d31eebc) - *HaoZeke*
- (**db**) record KEEP sharded LMDB decision for HPC writers - (654484e) - *HaoZeke*
- (**sphinx**) document energy/flags indexes and ecosystem links - (2ec563d) - *HaoZeke*
- CON/XYZ via readcon-core chemfiles; ASE not on I/O path - (ae9bfd4) - *HaoZeke*
- ASE legacy CON vs readcon/readcon-db roles - (6ed3a00) - *HaoZeke*
#### Tests
- (**db**) fix sharded corpus Arc path in parallel writer test - (261f17b) - *HaoZeke*
- (**db**) restore multiproc select test attribute - (e00419f) - *HaoZeke*
- (**db**) multiproc CLI concurrent select across OS processes - (1e394ce) - *HaoZeke*
#### Refactoring
- (**db**) delegate screening scalars to readcon-core index_proj - (00e1510) - *HaoZeke*
#### Chores
- (**db**) depend on readcon-core 0.14 for publish alignment - (e3217d4) - *HaoZeke*
- (**release**) pin readcon-core 0.14 for crates.io publish - (afdeb23) - *HaoZeke*
- restore path dep on readcon-core for LODE monorepo checkout - (b0f28bd) - *HaoZeke*
- drop unused iter binding in ingest - (70d98c1) - *HaoZeke*

- - -

## v0.1.0 - 2026-06-27
#### Releases
- (**0.1.0**) Heed corpus, xxHash3 exact match, C/C++/Python/Fortran - (1d23535) - *HaoZeke*
#### Features
- CLI, extXYZ export, metatrain/ASE workflows and tests - (c98a172) - *HaoZeke*
- Heed/LMDB corpus with ingest, get_frame, and Select indexes - (bd5ff1e) - *HaoZeke*
#### Documentation
- Sphinx site, marketing page, logo and brand kit - (b45f75b) - *HaoZeke*
- mark Heed ingest/select as implemented in v0.1 - (cb77643) - *HaoZeke*
- design embedded CON corpus store on Heed/LMDB - (ef78d7a) - *HaoZeke*
#### Chores
- gitignore docs venv and Sphinx build - (1467e10) - *HaoZeke*
- ignore target/ - (218b00e) - *HaoZeke*
