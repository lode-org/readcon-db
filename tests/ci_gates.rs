//! Structural gate for the toolchain of the cxx packager.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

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
    let packager_action = format!(
        "uses: dtolnay/rust-toolchain@5445741acf05630efa19e221cc588ebe0842b13d # {packager}\n"
    );
    let steps = workflow_steps(rel);
    let check = steps
        .iter()
        .position(|step| step.contains("run: bash scripts/check-cxx-dist.sh"))
        .unwrap_or_else(|| panic!("{rel} does not run scripts/check-cxx-dist.sh"));
    let before = &steps[..check];
    let packager_at = before
        .iter()
        .position(|step| step.contains(&packager_action))
        .unwrap_or_else(|| {
            panic!("{rel} does not install Rust {packager} with the SHA-pinned action")
        });
    let default_at = before
        .iter()
        .rposition(|step| step.contains("uses: dtolnay/rust-toolchain@"))
        .unwrap_or_else(|| panic!("{rel} installs no default Rust before the dist check"));
    assert!(
        packager_at < default_at,
        "{rel} must install Rust {packager} before the library toolchain"
    );
    let default = &before[default_at];
    assert!(
        default.contains(&format!("# {library}\n")),
        "{rel} must keep Rust {library} as the default toolchain:\n{default}"
    );
    assert!(
        !before.iter().any(|step| step.contains("rustup default")),
        "{rel} changes the default toolchain before scripts/check-cxx-dist.sh"
    );
    assert!(
        !before
            .iter()
            .any(|step| step.contains("rustup toolchain install")),
        "{rel} installs the packager with rustup instead of the SHA-pinned action"
    );
}

fn between<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
    let start_at = text
        .find(start)
        .unwrap_or_else(|| panic!("missing start marker {start:?}"));
    let rest = &text[start_at..];
    let end_at = rest
        .find(end)
        .unwrap_or_else(|| panic!("missing end marker {end:?} after {start:?}"));
    &rest[..end_at]
}

/// The Rust setup of the manylinux container script, with the `.ci-cargo`
/// directory moved to `$CARGO_HOME`.
#[cfg(unix)]
fn clib_rust_setup() -> String {
    let text = read(".github/workflows/c_lib_tarball.yml");
    let setup = between(
        &text,
        "export PATH=\"/io/src/.ci-cargo/bin:$PATH\"",
        "bash /io/packager/scripts/package-clib.sh",
    );
    setup
        .split("feat_args=()")
        .next()
        .unwrap()
        .replace("/io/src/.ci-cargo", "$CARGO_HOME")
}

#[cfg(unix)]
fn host_tool(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").expect("PATH is set"))
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("no {name} on PATH"))
}

#[cfg(unix)]
fn write_exe(path: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, body).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// The rustup installer that the stub curl prints: it puts rustup proxies
/// for the requested default toolchain in `$CARGO_HOME/bin`.
const STUB_RUSTUP_INIT: &str = r#"#!/bin/sh
cat <<'INIT'
set -eu
toolchain=
while [ $# -gt 0 ]; do
  if [ "$1" = --default-toolchain ]; then toolchain=$2; fi
  shift
done
mkdir -p "$CARGO_HOME/bin"
printf '#!/bin/sh\necho "rustc %s (rustup proxy)"\n' "$toolchain" > "$CARGO_HOME/bin/rustc"
printf '#!/bin/sh\n' > "$CARGO_HOME/bin/rustup"
chmod +x "$CARGO_HOME/bin/rustc" "$CARGO_HOME/bin/rustup"
INIT
"#;

/// Runs the manylinux Rust setup with `image_rustc` as the only Rust of the
/// image, if any.
#[cfg(unix)]
fn run_clib_rust_setup(index: usize, image_rustc: Option<&str>) -> std::process::Output {
    let root = std::env::temp_dir().join(format!("clib-rust-setup-{}-{index}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let (image_bin, tools) = (root.join("image"), root.join("tools"));
    fs::create_dir_all(&image_bin).unwrap();
    fs::create_dir_all(&tools).unwrap();
    if let Some(version) = image_rustc {
        write_exe(
            &image_bin.join("rustc"),
            &format!("#!/bin/sh\necho \"rustc {version} (image)\"\n"),
        );
    }
    write_exe(&tools.join("curl"), STUB_RUSTUP_INIT);
    for name in ["sh", "cat", "mkdir", "chmod", "grep"] {
        std::os::unix::fs::symlink(host_tool(name), tools.join(name)).unwrap();
    }
    let out = Command::new(host_tool("bash"))
        .arg("-c")
        .arg(format!("set -euo pipefail\n{}", clib_rust_setup()))
        .env_clear()
        .env("HOME", &root)
        .env("CARGO_HOME", root.join("cargo"))
        .env(
            "PATH",
            format!("{}:{}", image_bin.display(), tools.display()),
        )
        .output()
        .expect("run the manylinux Rust setup");
    let _ = fs::remove_dir_all(&root);
    out
}

#[cfg(unix)]
#[test]
fn manylinux_clib_packages_only_with_the_library_toolchain() {
    let library = cargo_field("rust-version");
    for (index, image_rustc) in [None, Some(library.as_str())].into_iter().enumerate() {
        let out = run_clib_rust_setup(index, image_rustc);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains(&format!("rustc {library} ")),
            "with image rustc {image_rustc:?} and no rustup the manylinux job does not \
             end on Rust {library}\nstatus: {:?}\nstdout:\n{stdout}\nstderr:\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let out = run_clib_rust_setup(2, Some("1.80.0"));
    assert!(
        !out.status.success(),
        "the manylinux job packages with an image rustc 1.80.0:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn sdist_maturin_pins_the_library_toolchain() {
    let text = read(".github/workflows/python-wheels.yml");
    let body = between(
        &text,
        "      - name: Build sdist\n",
        "      - name: Validate sdist\n",
    );
    assert!(
        body.contains("rust-toolchain: 1.91.1"),
        "the sdist maturin step has no Rust 1.91.1 pin:\n{body}"
    );
}

#[test]
fn changelog_records_the_1_91_1_requirement() {
    let text = read("CHANGELOG.md");
    let unreleased = between(&text, "## [Unreleased]", "## [0.4.0]");
    assert!(unreleased.contains("1.91.1"), "{unreleased}");
    assert!(unreleased.contains("1.88.0"), "{unreleased}");
}

#[test]
fn workflows_do_not_float_the_library_toolchain() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    let mut names: Vec<_> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|ent| ent.expect("workflow entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "yml"))
        .collect();
    names.sort();
    for path in names {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {name}: {e}"));
        assert!(!text.contains("# stable\n"), "{name} still installs stable");
        assert!(
            !text.contains("rustup toolchain install 1.88.0"),
            "{name} installs 1.88.0 with rustup"
        );
    }
    assert_eq!(
        read("scripts/package-cxx.sh")
            .lines()
            .find(|line| line.starts_with("export RUSTUP_TOOLCHAIN="))
            .map(str::trim),
        Some("export RUSTUP_TOOLCHAIN=1.88.0")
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

/// `dtolnay/rust-toolchain` at the commit that installs the library toolchain.
const LIBRARY_ACTION: &str =
    "uses: dtolnay/rust-toolchain@fb7dfc7c8b9dca345b1e79d24cccb47b5bbd5de6";

#[test]
fn docs_jobs_install_the_library_toolchain_before_rustdoc() {
    let library = cargo_field("rust-version");
    for rel in [
        ".github/workflows/ci_docs.yml",
        ".github/workflows/pages.yml",
    ] {
        let steps = workflow_steps(rel);
        let docs = steps
            .iter()
            .position(|step| step.contains("run: pixi r -e docs docbld"))
            .unwrap_or_else(|| panic!("{rel} does not build the docs"));
        assert!(
            steps[..docs].iter().any(|step| {
                step.contains(LIBRARY_ACTION) && step.contains(&format!(" # {library}\n"))
            }),
            "{rel} runs cargo doc in scripts/build-docs.sh without installing Rust {library}"
        );
    }
}
