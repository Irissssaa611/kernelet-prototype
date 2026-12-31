// SPDX-License-Identifier: MPL-2.0

#[path = "../endovisor/uapi/version.rs"]
mod version;

fn main() {
    version::main();
    let root = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let exporter = root.join("../typedio/core/export_abi.py");
    println!("cargo:rerun-if-changed={}", exporter.display());
    println!(
        "cargo:rerun-if-changed={}",
        root.join("../typedio/core/src/abi.rs").display()
    );
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    for (file, constants) in [
        (
            "typedio_irq_constants.rs",
            ["IRQ_LINES", "IRQ_PENDING_WORDS"],
        ),
        ("typedio_service_constants.rs", ["OPEN_QUEUE", "SUBMIT"]),
    ] {
        let status = std::process::Command::new("python3")
            .arg(&exporter)
            .args([
                "--format",
                "rust",
                "--constant",
                constants[0],
                "--constant",
                constants[1],
                "--output",
            ])
            .arg(output.join(file))
            .status()
            .expect("run TypedIO ABI exporter");
        assert!(status.success(), "TypedIO ABI generation failed");
    }
}
