// SPDX-License-Identifier: MPL-2.0

//! Imports the shared Kernelet interface version into vOSTD and runkl-sandbox.

use std::{env, fs, path::PathBuf};

pub(crate) fn main() {
    let version = include_str!("endovisor.h")
        .lines()
        .find_map(|line| line.strip_prefix("#define KLET_VERSION "))
        .expect("missing KLET_VERSION in endovisor.h")
        .trim()
        .parse::<u32>()
        .expect("invalid KLET_VERSION in endovisor.h");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("klet_version.rs"), version.to_string()).unwrap();
}
