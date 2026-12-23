//! The bytes of an exported extended XYZ file.

use std::collections::BTreeMap;

use readcon_core::types::ConFrameBuilder;
use readcon_db::{ConCorpus, Select};
use serde_json::json;

/// A cell with lattice vectors of its own, one open axis, an energy, and a
/// force on the first of two atoms. The second frame has only lengths and
/// angles.
#[test]
fn an_exported_file_has_the_layout_of_extended_xyz() {
    let mut tilted = ConFrameBuilder::new([6.0, 5.25, 8.125], [90.0; 3]);
    tilted.metadata(BTreeMap::from([
        ("energy".to_string(), json!(-12.5)),
        ("pbc".to_string(), json!([true, false, true])),
        (
            "lattice_vectors".to_string(),
            json!([[6.0, 0.25, 0.0], [1.5, 5.0, 0.0], [0.5, -0.25, 8.0]]),
        ),
    ]));
    tilted.add_atom("Cu", 0.5, 1.25, 2.0, [false; 3], 0, 63.546);
    tilted.add_atom("H", -1.5, 12345.625, 0.0, [false; 3], 1, 1.008);
    let mut tilted = tilted.build().unwrap();
    tilted.atom_data[0].set_force(Some([0.125, -0.25, 0.5]));

    let mut plain = ConFrameBuilder::new([10.0, 12.0, 15.0], [90.0; 3]);
    plain.add_atom("Si", 1.25, 2.5, 3.75, [false; 3], 0, 28.085);
    let plain = plain.build().unwrap();

    let dir = tempfile::tempdir().unwrap();
    let corpus = ConCorpus::open(dir.path().join("corpus")).unwrap();
    corpus.append_trajectory_frames(1, &[tilted], "t").unwrap();
    corpus.append_trajectory_frames(2, &[plain], "t").unwrap();
    let keys = corpus.select(&Select::new()).unwrap();
    let path = dir.path().join("frames.xyz");
    assert_eq!(corpus.export_extxyz(&keys, &path, "REF_energy").unwrap(), 2);

    let expected = concat!(
        "2\n",
        "Lattice=\"6.0000000000 0.2500000000 0.0000000000 ",
        "1.5000000000 5.0000000000 0.0000000000 ",
        "0.5000000000 -0.2500000000 8.0000000000\" ",
        "Properties=species:S:1:pos:R:3:forces:R:3 pbc=\"T F T\" ",
        "REF_energy=-12.5000000000\n",
        "Cu     0.5000000000     1.2500000000     2.0000000000",
        "     0.1250000000    -0.2500000000     0.5000000000\n",
        "H     -1.5000000000 12345.6250000000     0.0000000000",
        "     0.0000000000     0.0000000000     0.0000000000\n",
        "1\n",
        "Lattice=\"10.0000000000 0.0000000000 0.0000000000 ",
        "0.0000000000 12.0000000000 0.0000000000 ",
        "0.0000000000 0.0000000000 15.0000000000\" ",
        "Properties=species:S:1:pos:R:3 pbc=\"T T T\"\n",
        "Si     1.2500000000     2.5000000000     3.7500000000\n",
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
}
