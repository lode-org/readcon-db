#!/usr/bin/env python3
"""Build the readcon-db C ABI via cargo rustc and copy artifacts.

Used by meson.build. Headers are shipped; this script never invokes cbindgen.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path


def main(argv: list[str]) -> int:
    if len(argv) not in (9, 10):
        print(
            "usage: meson_cargo_build.py CARGO SRC_ROOT TARGET_DIR PROFILE "
            "SHARED_NAME STATIC_NAME OUT_SHARED OUT_STATIC [FEATURES]",
            file=sys.stderr,
        )
        return 2
    (
        cargo,
        src_root,
        target_dir,
        profile,
        shared_name,
        static_name,
        out_shared,
        out_static,
    ) = argv[1:9]
    features = argv[9] if len(argv) == 10 else ""
    src_root_p = Path(src_root)
    cmd = [
        cargo,
        "rustc",
        "--lib",
        "--manifest-path",
        str(src_root_p / "Cargo.toml"),
        "--target-dir",
        target_dir,
    ]
    if (src_root_p / "Cargo.lock").is_file():
        cmd.append("--locked")
    if (src_root_p / "vendor").is_dir():
        cmd.append("--offline")
    if profile == "release":
        cmd.append("--release")
    # The C ABI is only compiled with the capi feature.
    wanted = ["capi", *(f for f in features.replace(" ", ",").split(",") if f)]
    cmd.extend(["--features", ",".join(dict.fromkeys(wanted))])
    rustc_args = ["--crate-type=cdylib", "--crate-type=staticlib"]
    if shared_name.endswith(".so"):
        rustc_args.append(f"-Clink-arg=-Wl,-soname,{shared_name}")
    elif shared_name.endswith(".dylib"):
        rustc_args.append(f"-Clink-arg=-Wl,-install_name,@rpath/{shared_name}")
    cmd.extend(["--", *rustc_args])
    env = os.environ.copy()
    subprocess.check_call(cmd, cwd=src_root, env=env)
    cargo_target = env.get("CARGO_BUILD_TARGET", "").strip()
    if cargo_target:
        target_subdir = (
            Path(cargo_target).stem if cargo_target.endswith(".json") else cargo_target
        )
        built = Path(target_dir) / target_subdir / profile
    else:
        built = Path(target_dir) / profile
    shutil.copy2(built / shared_name, out_shared)
    shutil.copy2(built / static_name, out_static)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
