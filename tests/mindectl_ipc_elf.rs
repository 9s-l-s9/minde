// SPDX-License-Identifier: GPL-3.0-or-later

//! The native control client must start without loading the compositor's
//! libraries. The package build script emits libguile link flags for every
//! binary, so only the linker's `--as-needed` keeps them out; this reads the
//! ELF dynamic section of the built helper and fails if anything beyond the
//! C runtime is required.

use std::fs;

const ALLOWED: &[&str] = &[
    "libc.so",
    "libgcc_s.so",
    "libm.so",
    "libdl.so",
    "libpthread.so",
    "librt.so",
    "ld-linux",
];

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;
const DT_STRTAB: u64 = 5;

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

/// `DT_NEEDED` names of a little-endian ELF64 file.
fn needed_libraries(elf: &[u8]) -> Vec<String> {
    assert_eq!(&elf[..4], b"\x7fELF", "not an ELF file");
    assert_eq!(elf[4], 2, "expected ELF64");
    assert_eq!(elf[5], 1, "expected little-endian ELF");
    let program_headers = u64_at(elf, 0x20) as usize;
    let entry_size = u16_at(elf, 0x36) as usize;
    let entries = u16_at(elf, 0x38) as usize;

    let mut loads = Vec::new();
    let mut dynamic = None;
    for index in 0..entries {
        let header = program_headers + index * entry_size;
        let offset = u64_at(elf, header + 0x08);
        let address = u64_at(elf, header + 0x10);
        let file_size = u64_at(elf, header + 0x20);
        match u32_at(elf, header) {
            PT_LOAD => loads.push((address, offset, file_size)),
            PT_DYNAMIC => dynamic = Some((offset as usize, file_size as usize)),
            _ => {}
        }
    }
    // A static executable has no dynamic section and needs nothing.
    let Some((dynamic_offset, dynamic_size)) = dynamic else {
        return Vec::new();
    };

    let mut needed = Vec::new();
    let mut string_table = None;
    for entry in (dynamic_offset..dynamic_offset + dynamic_size).step_by(16) {
        let value = u64_at(elf, entry + 8);
        match u64_at(elf, entry) {
            DT_NULL => break,
            DT_NEEDED => needed.push(value),
            DT_STRTAB => string_table = Some(value),
            _ => {}
        }
    }
    let string_table = string_table.expect("dynamic section without DT_STRTAB");
    let (address, offset, _) = loads
        .into_iter()
        .find(|(address, _, size)| (*address..*address + *size).contains(&string_table))
        .expect("DT_STRTAB outside every loaded segment");
    let strings = (string_table - address + offset) as usize;

    needed
        .into_iter()
        .map(|name| {
            let start = strings + name as usize;
            let end = start + elf[start..].iter().position(|byte| *byte == 0).unwrap();
            String::from_utf8(elf[start..end].to_vec()).unwrap()
        })
        .collect()
}

#[test]
fn control_client_needs_only_the_c_runtime() {
    let path = env!("CARGO_BIN_EXE_mindectl-ipc");
    let needed = needed_libraries(&fs::read(path).unwrap());
    let unexpected: Vec<_> = needed
        .iter()
        .filter(|name| !ALLOWED.iter().any(|allowed| name.starts_with(allowed)))
        .collect();
    assert!(
        unexpected.is_empty(),
        "{path} must not need {unexpected:?} (all DT_NEEDED: {needed:?})"
    );
}

#[test]
fn the_parser_sees_the_compositor_libraries() {
    // Guards the check above against a parser that silently finds nothing.
    let path = env!("CARGO_BIN_EXE_minde");
    let needed = needed_libraries(&fs::read(path).unwrap());
    assert!(
        needed.iter().any(|name| name.contains("guile")),
        "expected libguile among {needed:?}"
    );
}
