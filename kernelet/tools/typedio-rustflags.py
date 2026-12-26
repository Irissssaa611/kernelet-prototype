#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Select and check host Rust hardening against the configured Linux tree."""
import argparse
from pathlib import Path
import shlex
import subprocess
import tempfile

# arch/x86/Makefile and scripts/generate_rust_target.rs in Linux 6.16.
# Jump tables moved from -Zno-jump-tables to -Cjump-tables in our rustc.
PROTECTIONS = {
    "CONFIG_X86_KERNEL_IBT": ["-Zcf-protection=branch", "-Cjump-tables=no"],
    "CONFIG_MITIGATION_RETPOLINE": ["-Zretpoline-external-thunk"],
    "CONFIG_MITIGATION_RETHUNK": ["-Zfunction-return=thunk-extern"],
    "CONFIG_MITIGATION_SLS": ["-Ctarget-feature=+harden-sls-ijmp,+harden-sls-ret"],
}
# No sysroot dependencies: Cargo rebuilds core with the same ABI flags later.
PROBE = '''#![feature(no_core, lang_items)]
#![no_core]
#![allow(internal_features)]
#[lang = "pointee_sized"] pub trait PointeeSized {}
#[lang = "meta_sized"] pub trait MetaSized: PointeeSized {}
#[lang = "sized"] pub trait Sized: MetaSized {}
#[lang = "copy"] pub trait Copy {}
#[unsafe(no_mangle)] pub unsafe extern "C" fn probe(callback: unsafe extern "C" fn()) {
    unsafe { callback() }
}
'''


def flags_for(config):
    enabled = set(config.splitlines())
    return {key: flags for key, flags in PROTECTIONS.items() if f"{key}=y" in enabled}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("config", type=Path)
    parser.add_argument("--rustc", default="rustc")
    args = parser.parse_args()
    selected = flags_for(args.config.read_text())
    flags = [flag for group in selected.values() for flag in group]
    if flags:
        with tempfile.TemporaryDirectory(prefix="typedio-rustflags-") as directory:
            source = Path(directory) / "probe.rs"
            source.write_text(PROBE)
            result = subprocess.run(
                [*shlex.split(args.rustc), "--edition=2024", "--crate-type=lib",
                 "--target=x86_64-unknown-none", "--emit=obj", "-Cpanic=abort",
                 *flags, str(source), "-o", str(source.with_suffix(".o"))],
                capture_output=True, text=True,
            )
            if result.returncode or "not a recognized feature" in result.stderr:
                parser.exit(1, "TypedIO: rustc cannot provide Linux protections "
                            + ", ".join(selected) + ":\n" + result.stderr)
    print(" ".join(flags))


if __name__ == "__main__":
    main()
