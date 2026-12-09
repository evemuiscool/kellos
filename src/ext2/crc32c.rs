//! CRC-32C (Castagnoli), as ext4 and jbd2 checksum their metadata.

const fn table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 { c = if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 }; k += 1; }
        t[i] = c;
        i += 1;
    }
    t
}

static TABLE: [u32; 256] = table();

/// The CRC register after `data`, starting from `crc`, with no final inversion: what
/// Linux's `crc32c(crc, data, len)` returns and ext4 stores (seeded with !0).
pub fn raw(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data { crc = TABLE[((crc ^ b as u32) & 0xff) as usize] ^ (crc >> 8); }
    crc
}

/// The standard CRC-32C of `data` (crc32c("123456789") = 0xE3069283).
pub fn crc32c(data: &[u8]) -> u32 { !raw(!0, data) }
