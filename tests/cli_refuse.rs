//! CLI dest/mint refuses. Integration test so `CARGO_BIN_EXE_readcon-db` is set.

use std::process::Command;

use readcon_db::ShardedConCorpus;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_readcon-db"))
}

#[test]
fn shard_select_missing_root_does_not_mint() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("nope");
    let st = bin()
        .args(["shard-select", root.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(!st.success());
    assert!(!root.join("shards.json").exists());
    assert!(!root.exists());
}

#[test]
fn compact_split_missing_src_does_not_mint() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("missing_src");
    let dest = dir.path().join("split_out");
    let st = bin()
        .args([
            "compact-split",
            src.to_str().unwrap(),
            dest.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(!st.success());
    assert!(!src.exists());
    assert!(!dest.exists());
}

#[test]
fn compact_export_refuses_sharded_without_flag() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("sharded");
    ShardedConCorpus::open(&root, 2).unwrap();
    let out = dir.path().join("out.xyz");
    let st = bin()
        .args([
            "compact-export-extxyz",
            root.to_str().unwrap(),
            out.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(!st.success());
    assert!(!root.join("data.mdb").exists());
    assert!(!out.exists());
}

#[test]
fn select_missing_path_does_not_mint() {
    let dir = tempfile::tempdir().unwrap();
    let corpus = dir.path().join("nope");
    let st = bin()
        .args(["select", corpus.to_str().unwrap(), "--symbol", "Cu"])
        .status()
        .unwrap();
    assert!(!st.success());
    assert!(!corpus.exists());
}

#[test]
fn cook_missing_path_does_not_mint() {
    let dir = tempfile::tempdir().unwrap();
    let corpus = dir.path().join("nope");
    let st = bin()
        .args([
            "cook-frame",
            corpus.to_str().unwrap(),
            "--traj",
            "1",
            "--frame",
            "0",
        ])
        .status()
        .unwrap();
    assert!(!st.success());
    assert!(!corpus.exists());
}

#[test]
fn shard_ingest_missing_manifest_does_not_mint() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("nope");
    let con = dir.path().join("t.con");
    std::fs::copy(
        concat!(env!("CARGO_MANIFEST_DIR"), "/resources/test/tiny_cuh2.con"),
        &con,
    )
    .unwrap();
    let st = bin()
        .args([
            "shard-ingest",
            root.to_str().unwrap(),
            "--shard",
            "0",
            "--start-id",
            "0",
            con.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(!st.success());
    assert!(!root.join("shards.json").exists());
    assert!(!root.exists());
}

#[test]
fn shard_ingest_wrong_start_does_not_mint_shard() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("hpc");
    ShardedConCorpus::open(&root, 2).unwrap();
    let con = dir.path().join("t.con");
    std::fs::copy(
        concat!(env!("CARGO_MANIFEST_DIR"), "/resources/test/tiny_cuh2.con"),
        &con,
    )
    .unwrap();
    let st = bin()
        .args([
            "shard-ingest",
            root.to_str().unwrap(),
            "--shard",
            "1",
            "--start-id",
            "0",
            con.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(!st.success());
    assert!(!root.join("shard_0001").join("data.mdb").exists());
}

#[test]
fn compact_join_missing_src_does_not_mint() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("nope");
    let dest = dir.path().join("joined");
    let st = bin()
        .args([
            "compact-join",
            src.to_str().unwrap(),
            dest.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(!st.success());
    assert!(!src.join("shards.json").exists());
    assert!(!src.exists());
    assert!(!dest.exists());
}

#[test]
fn reindex_missing_path_does_not_mint() {
    let dir = tempfile::tempdir().unwrap();
    let corpus = dir.path().join("nope");
    let st = bin()
        .args(["reindex", corpus.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(!st.success());
    assert!(!corpus.exists());
}

#[test]
fn migrate_missing_path_does_not_mint() {
    let dir = tempfile::tempdir().unwrap();
    let corpus = dir.path().join("nope");
    let st = bin()
        .args(["migrate", corpus.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(!st.success());
    assert!(!corpus.exists());
}

#[test]
fn recook_all_missing_path_does_not_mint() {
    let dir = tempfile::tempdir().unwrap();
    let corpus = dir.path().join("nope");
    let st = bin()
        .args(["recook-all", corpus.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(!st.success());
    assert!(!corpus.exists());
}

#[test]
fn delete_cooked_missing_path_does_not_mint() {
    let dir = tempfile::tempdir().unwrap();
    let corpus = dir.path().join("nope");
    let st = bin()
        .args([
            "delete-cooked",
            corpus.to_str().unwrap(),
            "--traj",
            "1",
            "--frame",
            "0",
        ])
        .status()
        .unwrap();
    assert!(!st.success());
    assert!(!corpus.exists());
}

#[test]
fn positions_missing_path_does_not_mint() {
    let dir = tempfile::tempdir().unwrap();
    let corpus = dir.path().join("nope");
    let st = bin()
        .args([
            "positions",
            corpus.to_str().unwrap(),
            "--traj",
            "1",
            "--frame",
            "0",
        ])
        .status()
        .unwrap();
    assert!(!st.success());
    assert!(!corpus.exists());
}

#[test]
fn shard_init_refuses_dcache_and_pnfs_paths() {
    for bad in [
        "/dcache/readcon_test_should_never_exist",
        "/pnfs/readcon_test_should_never_exist",
    ] {
        let out = bin()
            .args(["shard-init", bad, "--shards", "4"])
            .output()
            .unwrap();
        assert!(!out.status.success(), "expected failure for {bad}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("refusing live LMDB ingest"),
            "unexpected stderr for {bad}: {stderr}"
        );
    }
}
