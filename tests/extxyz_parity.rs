//! The extended XYZ writer of this crate and the one of readcon-core give the
//! same bytes: for every CON file of `resources/test`, and for frames that
//! reach each branch of the format.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use readcon_core::iterators::ConFrameIterator;
use readcon_core::types::{ConFrame, ConFrameBuilder};
use serde_json::{json, Value};

type Writer = fn(&mut Vec<u8>, &[ConFrame], &str) -> std::io::Result<()>;

fn text(writer: Writer, frames: &[ConFrame], energy_key: &str) -> String {
    let mut bytes = Vec::new();
    writer(&mut bytes, frames, energy_key).expect("a vector takes every write");
    String::from_utf8(bytes).expect("extended XYZ is text")
}

fn assert_same_bytes(what: &str, frames: &[ConFrame], energy_key: &str) {
    let here = text(readcon_db::write_frames_extxyz, frames, energy_key);
    let core = text(
        readcon_core::export_xyz::write_frames_extxyz,
        frames,
        energy_key,
    );
    assert!(!here.is_empty(), "{what}: nothing was written");
    assert_eq!(here, core, "{what}");
}

fn con_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("the directory of the test files") {
        let path = entry.expect("a directory entry").path();
        if path.is_dir() {
            con_files(&path, found);
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("con" | "convel")
        ) {
            found.push(path);
        }
    }
}

#[test]
fn both_writers_agree_on_the_test_files() {
    let mut files = Vec::new();
    con_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/test"),
        &mut files,
    );
    files.sort();
    let mut with_forces = 0;
    for file in &files {
        let con = std::fs::read_to_string(file).expect("a test file");
        let frames: Vec<ConFrame> = ConFrameIterator::new(&con)
            .collect::<Result<_, _>>()
            .expect("every test file is valid");
        with_forces += frames.iter().filter(|f| f.has_forces()).count();
        assert_same_bytes(&file.display().to_string(), &frames, "energy");
    }
    assert!(files.len() > 5, "{files:?}");
    assert!(with_forces > 0, "no test file has forces");
}

fn frame(angles: [f64; 3], metadata: Value) -> ConFrame {
    let mut builder = ConFrameBuilder::new([6.0, 5.25, 8.125], angles);
    let metadata: BTreeMap<String, Value> =
        serde_json::from_value(metadata).expect("the metadata is an object");
    builder.metadata(metadata);
    builder.add_atom("Cu", 0.5, 1.25, 2.0, [false; 3], 0, 63.546);
    builder.add_atom("H", -1.5e-7, 12345.6789, 1.0 / 3.0, [true; 3], 1, 1.008);
    builder.add_atom("Uuo", 1e9, -0.0, 5e-11, [false; 3], 2, 294.0);
    builder.build().expect("the frame is valid")
}

#[test]
fn both_writers_agree_on_every_branch_of_the_format() {
    let right = [90.0; 3];
    let tilted = [60.0, 80.0, 70.0];
    let rows = json!([[6.0, 0.25, 0.0], [1.5, 5.0, 0.0], [0.5, -0.25, 8.0]]);
    let cases = [
        ("no metadata", right, json!({})),
        ("angles of zero", [0.0; 3], json!({})),
        ("a cell from its angles", tilted, json!({})),
        (
            "lattice vectors",
            tilted,
            json!({ "lattice_vectors": rows }),
        ),
        (
            "two lattice vectors",
            tilted,
            json!({ "lattice_vectors": [[6.0, 0.0, 0.0], [0.0, 5.0, 0.0]] }),
        ),
        (
            "a lattice vector of two numbers",
            tilted,
            json!({ "lattice_vectors": [[6.0, 0.0, 0.0], [0.0, 5.0], [0.0, 0.0, 8.0]] }),
        ),
        ("open along b", right, json!({ "pbc": [true, false, true] })),
        (
            "open in all directions",
            right,
            json!({ "pbc": [false, false, false] }),
        ),
        ("an energy", right, json!({ "energy": -12.345678901234 })),
        ("an energy of zero", right, json!({ "energy": 0 })),
    ];
    for (what, angles, metadata) in cases {
        let plain = frame(angles, metadata);
        let mut all_forces = plain.clone();
        for (i, atom) in all_forces.atom_data.iter_mut().enumerate() {
            atom.set_force(Some([0.125 * i as f64, -0.25, 1.0 / 7.0]));
        }
        let mut one_force = plain.clone();
        one_force.atom_data[1].set_force(Some([0.5, -0.75, 1e-12]));
        assert_same_bytes(what, &[plain, all_forces, one_force], "REF_energy");
    }
}

#[test]
fn both_writers_agree_on_metadata_that_a_reader_would_refuse() {
    let rows = json!([["6.0", 0.25, 0.0], [1.5, 5.0, 0.0], [0.5, -0.25, 8.0]]);
    let cases = [
        ("an energy as text", "energy", json!("-1.25")),
        ("an energy that is no number", "energy", json!("unknown")),
        ("an energy of null", "energy", Value::Null),
        ("a lattice component as text", "lattice_vectors", rows),
        (
            "lattice vectors that are no array",
            "lattice_vectors",
            json!(6.0),
        ),
        ("periodicity as text", "pbc", json!("T F T")),
        ("periodicity of two axes", "pbc", json!([true, false])),
    ];
    for (what, key, value) in cases {
        let mut changed = frame([90.0; 3], json!({}));
        changed.header.metadata.insert(key.to_string(), value);
        assert_same_bytes(what, &[changed], "energy");
    }
}
