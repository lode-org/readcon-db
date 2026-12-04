//! CON major 4 is the spec this crate stores. The fixtures were written by
//! readcon-core (see `resources/test/con_v4/README.md`). Ingest keeps the
//! source span, and a later read parses that major. A major 3 file still ingests.

use std::path::{Path, PathBuf};

use readcon_core::iterators::ConFrameIterator;
use readcon_core::types::ConFrame;
use readcon_db::{ConCorpus, FrameKey};

const FIXTURES: [&str; 2] = ["tiny_cuh2_v4.con", "tiny_cuh2_v4.convel"];

fn v4_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/test/con_v4")
}

fn major3_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/test/eon36_lj_dimer.convel")
}

fn has_velocity(frame: &ConFrame) -> bool {
    frame.velocities.nrows() > 0 || frame.atom_data.iter().any(|atom| atom.velocity().is_some())
}

fn round_trip(path: &Path, major: u32) -> ConFrame {
    let text = std::fs::read_to_string(path).unwrap();
    assert!(
        text.contains(&format!("\"con_spec_version\":{major}")),
        "{}",
        path.display()
    );
    let source = ConFrameIterator::new(&text)
        .next()
        .unwrap()
        .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    assert_eq!(source.header.spec_version, major, "{}", path.display());

    let tmp = tempfile::tempdir().unwrap();
    let db = ConCorpus::open(tmp.path().join("c")).unwrap();
    let n = db.append_trajectory_path(1, path).unwrap();
    assert_eq!(n, 1, "{}", path.display());
    let meta = db.traj_meta(1).unwrap().unwrap();
    assert_eq!(meta.n_frames, 1);
    let key = FrameKey {
        traj_id: 1,
        frame_idx: 0,
    };
    let stored_text = db.get_frame_text(key).unwrap();
    assert!(
        text.contains(stored_text.trim_end_matches('\n')),
        "{}: stored span is not the source file",
        path.display()
    );
    let stored = db.get_frame(key).unwrap();
    assert_eq!(stored.header.spec_version, major);
    assert_eq!(stored.header.boxl, source.header.boxl);
    assert_eq!(stored.atom_data.len(), source.atom_data.len());
    for (got, exp) in stored.atom_data.iter().zip(source.atom_data.iter()) {
        assert_eq!(got.symbol.as_ref(), exp.symbol.as_ref());
        assert_eq!(got.atom_id, exp.atom_id);
    }
    let got_xyz: Vec<[f64; 3]> = (0..stored.atom_data.len())
        .map(|i| stored.xyz_at(i))
        .collect();
    let exp_xyz: Vec<[f64; 3]> = (0..source.atom_data.len())
        .map(|i| source.xyz_at(i))
        .collect();
    assert_eq!(got_xyz, exp_xyz);
    assert_eq!(has_velocity(&stored), has_velocity(&source));
    stored
}

#[test]
fn append_path_round_trips_major_4() {
    assert_eq!(readcon_core::CON_SPEC_VERSION, 4);
    for name in FIXTURES {
        let stored = round_trip(&v4_dir().join(name), 4);
        let velocities = name.ends_with(".convel");
        assert_eq!(has_velocity(&stored), velocities, "{name}");
    }
}

#[test]
fn ingest_directory_round_trips_major_4() {
    let tmp = tempfile::tempdir().unwrap();
    let db = ConCorpus::open(tmp.path().join("c")).unwrap();
    let ingested = db.ingest_directory(v4_dir(), 1).unwrap();
    assert_eq!(ingested.len(), FIXTURES.len());
    for (offset, (name, row)) in FIXTURES.iter().zip(ingested).enumerate() {
        let traj = 1 + offset as u64;
        assert_eq!(row.0, traj, "{name}");
        assert_eq!(row.1, 1, "{name}");
        let stored = db
            .get_frame(FrameKey {
                traj_id: traj,
                frame_idx: 0,
            })
            .unwrap();
        assert_eq!(stored.header.spec_version, 4, "{name}");
        assert_eq!(has_velocity(&stored), name.ends_with(".convel"), "{name}");
    }
}

#[test]
fn append_path_ingests_major_3() {
    let stored = round_trip(&major3_path(), 3);
    assert!(has_velocity(&stored));
}
