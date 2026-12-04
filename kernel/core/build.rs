// SPDX-License-Identifier: MPL-2.0

use std::{env, fs, path::PathBuf};

use xmas_elf::{ElfFile, sections::SectionData, symbol_table::Entry};

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_ARCH").unwrap() != "x86_64" {
        return;
    }

    println!("cargo::rerun-if-env-changed=VDSO_LIBRARY_DIR");
    let source = PathBuf::from(env::var_os("VDSO_LIBRARY_DIR").expect("missing VDSO_LIBRARY_DIR"))
        .join("vdso_x86_64.so");
    println!("cargo::rerun-if-changed={}", source.display());
    let mut image = fs::read(source).expect("cannot read the x86-64 vDSO");

    // Linux encodes the CPU in GDT selector 0x7b. OSTD has its own GDT, and
    // Kernelet runs on a Linux carrier whose CPU can differ from the guest CPU.
    // Both x86-64 kernels provide the expected CPU and NUMA node via getcpu(2).
    // mov eax, __NR_getcpu (309); syscall; ret
    let getcpu_syscall = [0xb8, 0x35, 0x01, 0, 0, 0x0f, 0x05, 0xc3];
    let elf = ElfFile::new(&image).expect("invalid x86-64 vDSO");
    let dynsym = elf
        .find_section_by_name(".dynsym")
        .expect("missing .dynsym");
    let SectionData::DynSymbolTable64(symbols) = dynsym.get_data(&elf).unwrap() else {
        panic!("expected a 64-bit dynamic symbol table");
    };
    let offsets = ["__vdso_getcpu", "getcpu"].map(|name| {
        let symbol = symbols
            .iter()
            .find(|s| s.get_name(&elf) == Ok(name))
            .unwrap_or_else(|| panic!("missing vDSO symbol {name}"));
        assert!(
            symbol.size() >= getcpu_syscall.len() as u64,
            "{name} is too small"
        );
        let section = elf.section_header(symbol.shndx()).unwrap();
        (section.offset() + (symbol.value() - section.address())) as usize
    });
    for offset in offsets {
        image[offset..offset + getcpu_syscall.len()].copy_from_slice(&getcpu_syscall);
    }

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("vdso_x86_64.so"), image).unwrap();
}
