#![no_main]

extern crate alloc;

#[path = "../../rust-os/src/elf.rs"]
mod elf;

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Exercise the complete ELF parser.
    let _ = elf::parse(data);

    // Exercise header discovery independently.
    let _ = elf::header_end(data);

    // Exercise parsing with different declared file sizes.
    if data.len() >= 8 {
        let file_size = u64::from_le_bytes(
            data[..8].try_into().unwrap()
        );

        if let Ok(parsed) = elf::parse_header(data, file_size) {
            let _ = parsed.is_dyn();
            let _ = parsed.span();
            let _ = parsed.phdr_vaddr();

            for header in parsed.loads() {
                let _ = header.vaddr;
                let _ = header.memsz;
            }

            let _ = parsed.interp();
        }
    }
});