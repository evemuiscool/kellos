//! The cryptography WPA2 is made of: SHA-1, SHA-256, HMAC, PBKDF2 and the 802.11 PRF
//! (keys from a password and nonces), AES-128 with CCM (data frames), and the
//! RFC 3394 key wrap (group keys in the handshake).
//!
//! Software only: the kernel doesn't keep SIMD state, so no AES-NI. AES uses tables,
//! whose cache footprint a local attacker could in principle time.
use alloc::vec::Vec;

// ---------------- SHA-1, SHA-256 ----------------

/// The padded 64-byte blocks of `parts`, one after another.
fn blocks(parts: &[&[u8]], mut f: impl FnMut(&[u8; 64])) {
    let (mut b, mut n, mut total) = ([0u8; 64], 0, 0u64);
    for p in parts {
        total += p.len() as u64;
        let mut p = *p;
        while !p.is_empty() {
            let k = p.len().min(64 - n);
            b[n..n + k].copy_from_slice(&p[..k]);
            p = &p[k..];
            n += k;
            if n == 64 { f(&b); n = 0; }
        }
    }
    b[n] = 0x80;
    b[n + 1..].fill(0);
    if n >= 56 { f(&b); b.fill(0); }
    b[56..].copy_from_slice(&(total * 8).to_be_bytes());
    f(&b);
}

pub fn sha1(parts: &[&[u8]]) -> [u8; 20] {
    let mut h = [0x67452301u32, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    blocks(parts, |b| {
        let mut w = [0u32; 80];
        for i in 0..16 { w[i] = u32::from_be_bytes(b[4 * i..4 * i + 4].try_into().unwrap()); }
        for i in 16..80 { w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1); }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, w) in w.iter().enumerate() {
            let (f, k) = match i / 20 {
                0 => (b & c | !b & d, 0x5A827999),
                1 => (b ^ c ^ d, 0x6ED9EBA1),
                2 => (b & c | b & d | c & d, 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*w);
            e = d; d = c; c = b.rotate_left(30); b = a; a = t;
        }
        for (h, v) in h.iter_mut().zip([a, b, c, d, e]) { *h = h.wrapping_add(v); }
    });
    let mut out = [0; 20];
    for (o, h) in out.chunks_mut(4).zip(h) { o.copy_from_slice(&h.to_be_bytes()); }
    out
}

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = [0x6a09e667u32, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    blocks(parts, |b| {
        let mut w = [0u32; 64];
        for i in 0..16 { w[i] = u32::from_be_bytes(b[4 * i..4 * i + 4].try_into().unwrap()); }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ w[i - 15] >> 3;
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ w[i - 2] >> 10;
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = v[4] & v[5] ^ !v[4] & v[6];
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K256[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let t2 = s0.wrapping_add(v[0] & v[1] ^ v[0] & v[2] ^ v[1] & v[2]);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for (h, v) in h.iter_mut().zip(v) { *h = h.wrapping_add(v); }
    });
    let mut out = [0; 32];
    for (o, h) in out.chunks_mut(4).zip(h) { o.copy_from_slice(&h.to_be_bytes()); }
    out
}

// ---------------- HMAC and what is derived with it ----------------

pub fn hmac_sha1(key: &[u8], parts: &[&[u8]]) -> [u8; 20] {
    let mut k = [0u8; 64];
    if key.len() > 64 { k[..20].copy_from_slice(&sha1(&[key])); } else { k[..key.len()].copy_from_slice(key); }
    let (ipad, opad) = (k.map(|b| b ^ 0x36), k.map(|b| b ^ 0x5c));
    // At most 5 parts are ever signed together.
    let mut v: [&[u8]; 6] = [&[]; 6];
    v[0] = &ipad;
    v[1..1 + parts.len()].copy_from_slice(parts);
    let inner = sha1(&v[..1 + parts.len()]);
    sha1(&[&opad, &inner])
}

/// The pairwise master key of a WPA2 network: PBKDF2-HMAC-SHA1(password, SSID, 4096).
pub fn wpa_psk(password: &[u8], ssid: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, o) in out.chunks_mut(20).enumerate() {
        let mut u = hmac_sha1(password, &[ssid, &(i as u32 + 1).to_be_bytes()]);
        let mut t = u;
        for _ in 1..4096 {
            u = hmac_sha1(password, &[&u]);
            for (t, u) in t.iter_mut().zip(u) { *t ^= u; }
        }
        o.copy_from_slice(&t[..o.len()]);
    }
    out
}

/// 802.11's PRF (HMAC-SHA1), filling `out`.
pub fn prf_sha1(key: &[u8], label: &str, data: &[u8], out: &mut [u8]) {
    for (i, o) in out.chunks_mut(20).enumerate() {
        o.copy_from_slice(&hmac_sha1(key, &[label.as_bytes(), &[0], data, &[i as u8]])[..o.len()]);
    }
}

// ---------------- AES-128 ----------------

const fn xtime(b: u8) -> u8 { b << 1 ^ (if b & 0x80 != 0 { 0x1b } else { 0 }) }

const fn sboxes() -> ([u8; 256], [u8; 256]) {
    let (mut s, mut inv) = ([0u8; 256], [0u8; 256]);
    // p runs through every non-zero element (powers of 3), q through their inverses.
    let (mut p, mut q) = (1u8, 1u8);
    loop {
        p ^= xtime(p);
        q ^= q << 1;
        q ^= q << 2;
        q ^= q << 4;
        if q & 0x80 != 0 { q ^= 0x09; }
        let x = q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4) ^ 0x63;
        s[p as usize] = x;
        inv[x as usize] = p;
        if p == 1 { break; }
    }
    s[0] = 0x63;
    inv[0x63] = 0;
    (s, inv)
}
static SBOX: [u8; 256] = sboxes().0;
static INV_SBOX: [u8; 256] = sboxes().1;

/// SubBytes and MixColumns of a column's top byte; the other rows are rotations of it.
static TE: [u32; 256] = {
    let s = sboxes().0;
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let x = s[i];
        t[i] = u32::from_be_bytes([xtime(x), x, x, xtime(x) ^ x]);
        i += 1;
    }
    t
};

#[derive(Clone)]
pub struct Aes { rk: [u32; 44] }

impl Aes {
    pub fn new(key: &[u8; 16]) -> Aes {
        let mut rk = [0u32; 44];
        for i in 0..4 { rk[i] = u32::from_be_bytes(key[4 * i..4 * i + 4].try_into().unwrap()); }
        let mut rcon = 1u8;
        for i in 4..44 {
            let mut t = rk[i - 1];
            if i % 4 == 0 {
                t = u32::from_be_bytes(t.rotate_left(8).to_be_bytes().map(|b| SBOX[b as usize])) ^ (rcon as u32) << 24;
                rcon = xtime(rcon);
            }
            rk[i] = rk[i - 4] ^ t;
        }
        Aes { rk }
    }

    pub fn encrypt(&self, b: &mut [u8; 16]) {
        let mut s = [0u32; 4];
        for i in 0..4 { s[i] = u32::from_be_bytes(b[4 * i..4 * i + 4].try_into().unwrap()) ^ self.rk[i]; }
        for r in 1..10 {
            let t = |i: usize| TE[(s[i] >> 24) as usize] ^ TE[(s[(i + 1) % 4] >> 16) as usize & 255].rotate_right(8)
                ^ TE[(s[(i + 2) % 4] >> 8) as usize & 255].rotate_right(16) ^ TE[s[(i + 3) % 4] as usize & 255].rotate_right(24)
                ^ self.rk[4 * r + i];
            s = [t(0), t(1), t(2), t(3)];
        }
        for i in 0..4 {
            let v = [s[i] >> 24, s[(i + 1) % 4] >> 16, s[(i + 2) % 4] >> 8, s[(i + 3) % 4]].map(|x| SBOX[x as usize & 255]);
            b[4 * i..4 * i + 4].copy_from_slice(&(u32::from_be_bytes(v) ^ self.rk[40 + i]).to_be_bytes());
        }
    }

    /// Only for key unwrapping: no tables, slow.
    pub fn decrypt(&self, b: &mut [u8; 16]) {
        let add = |b: &mut [u8; 16], r: usize| for i in 0..16 { b[i] ^= self.rk[4 * r + i / 4].to_be_bytes()[i % 4]; };
        add(b, 10);
        for r in (0..10).rev() {
            let s = *b;
            for i in 0..16 { b[(i + 4 * (i % 4)) % 16] = INV_SBOX[s[i] as usize]; }
            add(b, r);
            if r == 0 { break; }
            for c in b.chunks_mut(4) {
                // InvMixColumns is MixColumns after adding 4 * (a0 ^ a2), 4 * (a1 ^ a3).
                let (u, v) = (xtime(xtime(c[0] ^ c[2])), xtime(xtime(c[1] ^ c[3])));
                let a = [c[0] ^ u, c[1] ^ v, c[2] ^ u, c[3] ^ v];
                let all = a[0] ^ a[1] ^ a[2] ^ a[3];
                for i in 0..4 { c[i] = a[i] ^ all ^ xtime(a[i] ^ a[(i + 1) % 4]); }
            }
        }
    }
}

/// Compare without stopping at the first difference.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |d, (a, b)| d | a ^ b) == 0
}

// ---------------- CCM with an 8-byte MIC and a 13-byte nonce (CCMP) ----------------

pub const MIC: usize = 8;

fn xor_in(x: &mut [u8; 16], data: &[u8]) { for (x, d) in x.iter_mut().zip(data) { *x ^= d; } }

/// CBC-MAC over the header (first block, additional data), before any payload.
fn ccm_start(aes: &Aes, nonce: &[u8; 13], aad: &[u8], len: usize) -> [u8; 16] {
    let mut x = [0u8; 16];
    x[0] = 0x59; // additional data, 8-byte MIC, 2-byte length
    x[1..14].copy_from_slice(nonce);
    x[14..].copy_from_slice(&(len as u16).to_be_bytes());
    aes.encrypt(&mut x);
    // The additional data is at most 30 bytes: with its length, two blocks.
    let mut a = [0u8; 32];
    a[..2].copy_from_slice(&(aad.len() as u16).to_be_bytes());
    a[2..2 + aad.len()].copy_from_slice(aad);
    for b in a[..(2 + aad.len()).next_multiple_of(16)].chunks(16) { xor_in(&mut x, b); aes.encrypt(&mut x); }
    x
}

fn ccm_stream(aes: &Aes, nonce: &[u8; 13], ctr: u16) -> [u8; 16] {
    let mut a = [0u8; 16];
    a[0] = 1;
    a[1..14].copy_from_slice(nonce);
    a[14..].copy_from_slice(&ctr.to_be_bytes());
    aes.encrypt(&mut a);
    a
}

/// Encrypt `data` in place and return the MIC to append.
pub fn ccm_encrypt(aes: &Aes, nonce: &[u8; 13], aad: &[u8], data: &mut [u8]) -> [u8; MIC] {
    let mut x = ccm_start(aes, nonce, aad, data.len());
    for (i, b) in data.chunks_mut(16).enumerate() {
        xor_in(&mut x, b);
        aes.encrypt(&mut x);
        for (b, s) in b.iter_mut().zip(ccm_stream(aes, nonce, i as u16 + 1)) { *b ^= s; }
    }
    xor_in(&mut x, &ccm_stream(aes, nonce, 0));
    x[..MIC].try_into().unwrap()
}

/// Decrypt `data` (payload, then the MIC) in place; false if the MIC is wrong.
pub fn ccm_decrypt(aes: &Aes, nonce: &[u8; 13], aad: &[u8], data: &mut [u8]) -> bool {
    if data.len() < MIC { return false; }
    let (data, mic) = data.split_at_mut(data.len() - MIC);
    let mut x = ccm_start(aes, nonce, aad, data.len());
    for (i, b) in data.chunks_mut(16).enumerate() {
        for (b, s) in b.iter_mut().zip(ccm_stream(aes, nonce, i as u16 + 1)) { *b ^= s; }
        xor_in(&mut x, b);
        aes.encrypt(&mut x);
    }
    xor_in(&mut x, &ccm_stream(aes, nonce, 0));
    same(&x[..MIC], mic)
}

// ---------------- AES key wrap (RFC 3394) ----------------

pub fn key_wrap(kek: &[u8; 16], plain: &[u8]) -> Vec<u8> {
    let aes = Aes::new(kek);
    let mut out = alloc::vec![0xA6u8; 8];
    out.extend_from_slice(plain);
    let n = plain.len() / 8;
    for j in 0..6 {
        for i in 1..=n {
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&out[..8]);
            b[8..].copy_from_slice(&out[8 * i..8 * i + 8]);
            aes.encrypt(&mut b);
            let t = u64::from_be_bytes(b[..8].try_into().unwrap()) ^ (n * j + i) as u64;
            out[..8].copy_from_slice(&t.to_be_bytes());
            out[8 * i..8 * i + 8].copy_from_slice(&b[8..]);
        }
    }
    out
}

/// None if the wrapped key was damaged or the key is wrong.
pub fn key_unwrap(kek: &[u8; 16], wrapped: &[u8]) -> Option<Vec<u8>> {
    if wrapped.len() < 24 || wrapped.len() % 8 != 0 { return None; }
    let aes = Aes::new(kek);
    let mut v = wrapped.to_vec();
    let n = wrapped.len() / 8 - 1;
    for j in (0..6).rev() {
        for i in (1..=n).rev() {
            let mut b = [0u8; 16];
            let a = u64::from_be_bytes(v[..8].try_into().unwrap()) ^ (n * j + i) as u64;
            b[..8].copy_from_slice(&a.to_be_bytes());
            b[8..].copy_from_slice(&v[8 * i..8 * i + 8]);
            aes.decrypt(&mut b);
            v[..8].copy_from_slice(&b[..8]);
            v[8 * i..8 * i + 8].copy_from_slice(&b[8..]);
        }
    }
    same(&v[..8], &[0xA6; 8]).then(|| v.split_off(8))
}
