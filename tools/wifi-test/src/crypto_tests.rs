//! Published test vectors.
use crate::crypto::*;

fn hex(s: &str) -> Vec<u8> {
    let s: String = s.split_whitespace().collect();
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}
fn arr<const N: usize>(s: &str) -> [u8; N] { hex(s).try_into().unwrap() }

#[test]
fn hashes() { // FIPS 180-4 examples, RFC 2202 case 2
    assert_eq!(sha1(&[b"abc"]), arr("a9993e364706816aba3e25717850c26c9cd0d89d"));
    let two = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    assert_eq!(sha1(&[two]), arr("84983e441c3bd26ebaae4aa1f95129e5e54670f1"));
    assert_eq!(sha256(&[b"abc"]), arr("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));
    assert_eq!(sha256(&[&two[..9], &two[9..]]), arr("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"));
    assert_eq!(hmac_sha1(b"Jefe", &[b"what do ya want ", b"for nothing?"]), arr("effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"));
}

#[test]
fn psk() { // IEEE 802.11-2016 J.4.2
    assert_eq!(wpa_psk(b"password", b"IEEE"), arr("f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e"));
    assert_eq!(wpa_psk(b"ThisIsAPassword", b"ThisIsASSID"), arr("0dc0d6eb90555ed6419756b9a15ec3e3209b63df707dd508d14581f8982721af"));
}

#[test]
fn prf() { // IEEE 802.11-2016 J.3.2 test case 1
    let mut out = [0; 64];
    prf_sha1(&[0x0b; 20], "prefix", b"Hi There", &mut out);
    assert_eq!(out.to_vec(), hex("bcd4c650b30b9684951829e0d75f9d54b862175ed9f00606e17d8da35402ffee75df78c3d31e0f889f012120c0862beb67753e7439ae242edb8373698356cf5a"));
}

#[test]
fn aes() { // FIPS 197 C.1
    let k = Aes::new(&arr("000102030405060708090a0b0c0d0e0f"));
    let mut b = arr("00112233445566778899aabbccddeeff");
    k.encrypt(&mut b);
    assert_eq!(b, arr("69c4e0d86a7b0430d8cdb78070b4c55a"));
    k.decrypt(&mut b);
    assert_eq!(b, arr("00112233445566778899aabbccddeeff"));
}

#[test]
fn ccmp() { // IEEE 802.11-2016 J.6.4
    let k = Aes::new(&arr("c97c1f67ce371185514a8a19f2bdd52f"));
    let nonce = arr("005030f1844408b5039776e70c");
    let aad = hex("08400fd2e128a57c5030f1844408abaea5b8fcba0000");
    let plain = hex("f8ba1a55d02f85ae967bb62fb6cda8eb7e78a050");
    let mut d = plain.clone();
    let mic = ccm_encrypt(&k, &nonce, &aad, &mut d);
    assert_eq!(d, hex("f3d0a2fe9a3dbf2342a643e43246e80c3c04d019"));
    assert_eq!(mic, arr("7845ce0b16f97623"));
    d.extend(mic);
    let mut bad = d.clone();
    assert!(ccm_decrypt(&k, &nonce, &aad, &mut d));
    assert_eq!(d[..20], plain);
    bad[3] ^= 1;
    assert!(!ccm_decrypt(&k, &nonce, &aad, &mut bad));
}

#[test]
fn wrap() { // RFC 3394 4.1
    let kek = arr("000102030405060708090a0b0c0d0e0f");
    let key = hex("00112233445566778899aabbccddeeff");
    let w = key_wrap(&kek, &key);
    assert_eq!(w, hex("1fa68b0a8112b447aef34bd8fb5a7b829d3e862371d2cfe5"));
    assert_eq!(key_unwrap(&kek, &w), Some(key));
    let mut bad = w; bad[9] ^= 4;
    assert_eq!(key_unwrap(&kek, &bad), None);
}
