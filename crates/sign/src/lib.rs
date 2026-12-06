//! Hybrid release-manifest signatures for Sweet IME.
//!
//! Ed25519 stays the classical half; ML-DSA-65 (FIPS 204) is the
//! post-quantum half. New clients require both when both public keys are
//! compiled in, so a break in either family alone cannot forge an update.
//! The `ml-dsa` implementation has not been independently audited, which is
//! exactly why it is paired with Ed25519 rather than used on its own.

use base64::Engine as _;
use ml_dsa::{
    EncodedSignature, EncodedVerifyingKey, Generate, MlDsa65, Seed, Signature, SigningKey,
    VerifyingKey,
};
use ml_dsa::{Signer, Verifier};

const B64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

/// The parameter set used for release manifests. ML-DSA-65 is NIST category 3
/// (192-bit), the balance recommended by FIPS 204.
pub type Params = MlDsa65;

/// Encodes a verifying key as base64 (the repository variable form).
pub fn public_key_b64(key: &VerifyingKey<Params>) -> String {
    B64.encode(key.encode())
}

/// Decodes a base64 ML-DSA-65 verifying key.
pub fn decode_public_key(text: &str) -> Result<VerifyingKey<Params>, String> {
    let bytes = B64
        .decode(text.trim())
        .map_err(|e| format!("公開鍵を読めません: {e}"))?;
    let bytes: EncodedVerifyingKey<Params> = bytes
        .try_into()
        .map_err(|_| "ML-DSA 公開鍵の長さが違います".to_string())?;
    // A correct-length but invalid key must not panic the settings app.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        VerifyingKey::decode(&bytes)
    }))
    .map_err(|_| "ML-DSA 公開鍵が不正です".to_string())
}

/// Verifies a base64 ML-DSA-65 signature over `data`.
pub fn verify(
    public_key: &VerifyingKey<Params>,
    data: &[u8],
    signature: &str,
) -> Result<(), String> {
    let bytes = B64
        .decode(signature.trim())
        .map_err(|e| format!("署名を読めません: {e}"))?;
    let bytes: EncodedSignature<Params> = bytes
        .try_into()
        .map_err(|_| "ML-DSA 署名の長さが違います".to_string())?;
    let signature =
        Signature::decode(&bytes).ok_or_else(|| "ML-DSA 署名を読めません".to_string())?;
    public_key
        .verify(data, &signature)
        .map_err(|_| "ML-DSA 署名が一致しません".to_string())
}

/// Signs `data` with a 32-byte seed and returns the base64 signature.
pub fn sign(seed: &Seed, data: &[u8]) -> String {
    let key = SigningKey::<Params>::from_seed(seed);
    B64.encode(key.sign(data).encode())
}

/// The base64 public key for a 32-byte seed.
pub fn public_key_for_seed(seed: &Seed) -> String {
    let key = SigningKey::<Params>::from_seed(seed);
    public_key_b64(key.as_ref())
}

/// Generates a new 32-byte seed.
pub fn generate_seed() -> Seed {
    SigningKey::<Params>::generate().to_seed()
}

/// Encodes a seed as base64 (the signing-key secret form).
pub fn seed_b64(seed: &Seed) -> String {
    B64.encode(seed)
}

/// Decodes a base64 32-byte seed.
pub fn decode_seed(text: &str) -> Result<Seed, String> {
    let bytes = B64
        .decode(text.trim())
        .map_err(|e| format!("署名鍵を読めません: {e}"))?;
    bytes
        .try_into()
        .map_err(|_| "署名鍵の長さが違います".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed() -> Seed {
        Seed::from([7u8; 32])
    }

    #[test]
    fn signs_and_verifies_a_manifest() {
        let seed = seed();
        let key = decode_public_key(&public_key_for_seed(&seed)).unwrap();
        let data = b"# sweet-ime-release v1.0.0\n";
        let signature = sign(&seed, data);
        assert!(verify(&key, data, &signature).is_ok());
        assert!(verify(&key, b"# sweet-ime-release v1.0.1\n", &signature).is_err());
    }

    #[test]
    fn rejects_a_damaged_signature() {
        let seed = seed();
        let key = decode_public_key(&public_key_for_seed(&seed)).unwrap();
        let data = b"manifest";
        let mut signature = sign(&seed, data);
        let last = signature.pop().unwrap();
        signature.push(if last == 'A' { 'B' } else { 'A' });
        assert!(verify(&key, data, &signature).is_err());
    }

    #[test]
    fn decodes_the_seed_it_wrote() {
        let seed = seed();
        assert_eq!(decode_seed(&seed_b64(&seed)).unwrap(), seed);
    }

    #[test]
    fn rejects_a_public_key_of_the_wrong_length() {
        assert!(decode_public_key("AAAA").is_err());
    }
}
