//! Structural gate for the toolchain of the cxx packager.

use std::fs;
use std::path::PathBuf;

fn read(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// Value of `key = "..."` on its own line in Cargo.toml.
fn cargo_field(key: &str) -> String {
    let prefix = format!("{key} = \"");
    read("Cargo.toml")
        .lines()
        .find_map(|line| {
            line.strip_prefix(&prefix)?
                .strip_suffix('"')
                .map(str::to_owned)
        })
        .unwrap_or_else(|| panic!("Cargo.toml has no {key}"))
}

/// Each `      - ` step of a workflow, with the lines under it.
fn workflow_steps(rel: &str) -> Vec<String> {
    let mut steps: Vec<String> = Vec::new();
    for line in read(rel).lines() {
        if line.starts_with("      - ") {
            steps.push(String::new());
        }
        if let Some(step) = steps.last_mut() {
            step.push_str(line);
            step.push('\n');
        }
    }
    steps
}

fn packager_toolchain() -> String {
    read("scripts/package-cxx.sh")
        .lines()
        .find_map(|line| {
            line.strip_prefix("export RUSTUP_TOOLCHAIN=")
                .map(str::to_owned)
        })
        .expect("scripts/package-cxx.sh exports no RUSTUP_TOOLCHAIN")
}

#[test]
fn cxx_dist_job_adds_the_packager_toolchain_before_the_dist_check() {
    let rel = ".github/workflows/ci_cxx.yml";
    let packager = packager_toolchain();
    let library = cargo_field("rust-version");
    let install =
        format!("run: rustup toolchain install {packager} --profile minimal --no-self-update");
    let steps = workflow_steps(rel);
    let check = steps
        .iter()
        .position(|step| step.contains("run: bash scripts/check-cxx-dist.sh"))
        .unwrap_or_else(|| panic!("{rel} does not run scripts/check-cxx-dist.sh"));
    let before = &steps[..check];
    assert!(
        before.iter().any(|step| step.contains(&install)),
        "{rel} does not install Rust {packager} before scripts/check-cxx-dist.sh"
    );
    let default = before
        .iter()
        .rfind(|step| step.contains("uses: dtolnay/rust-toolchain@"))
        .unwrap_or_else(|| panic!("{rel} installs no default Rust before the dist check"));
    assert!(
        default.contains(&format!("# {library}\n")),
        "{rel} must keep Rust {library} as the default toolchain:\n{default}"
    );
    assert!(
        !before.iter().any(|step| step.contains("rustup default")),
        "{rel} changes the default toolchain before scripts/check-cxx-dist.sh"
    );
}

#[test]
fn cxx_tarball_job_installs_the_packager_toolchain() {
    let rel = ".github/workflows/cxx_tarball.yml";
    let packager = packager_toolchain();
    let steps = workflow_steps(rel);
    let pack = steps
        .iter()
        .position(|step| step.contains("bash scripts/package-cxx.sh"))
        .unwrap_or_else(|| panic!("{rel} does not run scripts/package-cxx.sh"));
    assert!(
        steps[..pack]
            .iter()
            .any(|step| step.contains("uses: dtolnay/rust-toolchain@")
                && step.contains(&format!("# {packager}\n"))),
        "{rel} does not install Rust {packager} before scripts/package-cxx.sh"
    );
}
