//! Ed25519 signatures of repository indexes. Keys and signatures are hex text: a secret
//! key file holds the 32-byte seed, a public key file (`/etc/kpkg/keys/*.pub`) the
//! 32-byte key, `index.json.sig` the 64-byte signature of `index.json`'s bytes.
use crate::{hex, unhex};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

pub fn generate() -> Result<(String, String), String> {
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed).map_err(|e| format!("no random numbers: {}", e))?;
    let k = SigningKey::from_bytes(&seed);
    Ok((hex(&seed), hex(k.verifying_key().as_bytes())))
}

fn secret(key_hex: &str) -> Result<SigningKey, String> {
    let b: [u8; 32] = unhex(key_hex).and_then(|v| v.try_into().ok()).ok_or("not a secret key (64 hex digits)")?;
    Ok(SigningKey::from_bytes(&b))
}

pub fn public_of(key_hex: &str) -> Result<String, String> { Ok(hex(secret(key_hex)?.verifying_key().as_bytes())) }

pub fn sign(key_hex: &str, data: &[u8]) -> Result<String, String> { Ok(hex(&secret(key_hex)?.sign(data).to_bytes())) }

/// Whether `sig_hex` is a signature of `data` by `pub_hex`.
pub fn verify(pub_hex: &str, data: &[u8], sig_hex: &str) -> bool {
    let Some(k) = unhex(pub_hex).and_then(|v| <[u8; 32]>::try_from(v).ok()) else { return false };
    let Ok(k) = VerifyingKey::from_bytes(&k) else { return false };
    let Some(s) = unhex(sig_hex).and_then(|v| <[u8; 64]>::try_from(v).ok()) else { return false };
    k.verify_strict(data, &Signature::from_bytes(&s)).is_ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn round_trip() {
        let (sk, pk) = super::generate().unwrap();
        let sig = super::sign(&sk, b"index").unwrap();
        assert!(super::verify(&pk, b"index", &sig));
        assert!(!super::verify(&pk, b"indey", &sig));
        let (_, other) = super::generate().unwrap();
        assert!(!super::verify(&other, b"index", &sig));
        assert_eq!(super::public_of(&sk).unwrap(), pk);
    }
}
