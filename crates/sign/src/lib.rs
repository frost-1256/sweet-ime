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
use ml_dsa::{Signer as MlDsaSigner, Verifier as MlDsaVerifier};
use p384::ecdsa::{
    Signature as P384Signature, SigningKey as P384SigningKey, VerifyingKey as P384VerifyingKey,
};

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

/// The P-384 secret key is a 48-byte scalar; the public key is an
/// uncompressed SEC1 point (97 bytes).
pub const P384_SECRET_BYTES: usize = 48;

/// Generates a P-384 key pair: the base64 secret scalar and the base64
/// uncompressed public point.
pub fn p384_generate() -> (String, String) {
    let key = P384SigningKey::generate();
    let secret = B64.encode(key.to_bytes().as_slice());
    let public = B64.encode(key.verifying_key().to_sec1_point(false).as_ref());
    (secret, public)
}

/// The base64 public key for a base64 P-384 secret scalar.
pub fn p384_public_key(secret: &str) -> Result<String, String> {
    Ok(B64.encode(
        p384_signing_key(secret)?
            .verifying_key()
            .to_sec1_point(false)
            .as_ref(),
    ))
}

/// Decodes a base64 uncompressed P-384 public point.
pub fn decode_p384_public_key(text: &str) -> Result<P384VerifyingKey, String> {
    let bytes = B64
        .decode(text.trim())
        .map_err(|e| format!("公開鍵を読めません: {e}"))?;
    P384VerifyingKey::from_sec1_bytes(&bytes).map_err(|_| "P-384 公開鍵が不正です".to_string())
}

/// Signs `data` with a base64 P-384 secret scalar and returns the base64
/// fixed-size signature (r || s). The signature uses the curve's SHA-384
/// digest and RFC 6979 deterministic nonces.
pub fn p384_sign(secret: &str, data: &[u8]) -> Result<String, String> {
    let key = p384_signing_key(secret)?;
    let signature: P384Signature = key.sign(data);
    Ok(B64.encode(signature.to_bytes().as_slice()))
}

/// Verifies a base64 fixed-size P-384 signature over `data`.
pub fn p384_verify(
    public_key: &P384VerifyingKey,
    data: &[u8],
    signature: &str,
) -> Result<(), String> {
    let bytes = B64
        .decode(signature.trim())
        .map_err(|e| format!("署名を読めません: {e}"))?;
    let signature =
        P384Signature::from_slice(&bytes).map_err(|_| "P-384 署名が不正です".to_string())?;
    public_key
        .verify(data, &signature)
        .map_err(|_| "P-384 署名が一致しません".to_string())
}

fn p384_signing_key(secret: &str) -> Result<P384SigningKey, String> {
    let bytes = B64
        .decode(secret.trim())
        .map_err(|e| format!("署名鍵を読めません: {e}"))?;
    if bytes.len() != P384_SECRET_BYTES {
        return Err("P-384 署名鍵の長さが違います".to_string());
    }
    P384SigningKey::from_slice(&bytes).map_err(|_| "P-384 署名鍵が不正です".to_string())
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
    fn signs_and_verifies_p384_manifests() {
        let (secret, public) = p384_generate();
        let key = decode_p384_public_key(&public).unwrap();
        let data = b"# sweet-ime-release v1.0.0\n";
        let signature = p384_sign(&secret, data).unwrap();
        assert!(p384_verify(&key, data, &signature).is_ok());
        assert!(p384_verify(&key, b"# sweet-ime-release v1.0.1\n", &signature).is_err());
    }

    #[test]
    fn rejects_a_damaged_p384_signature() {
        let (secret, public) = p384_generate();
        let key = decode_p384_public_key(&public).unwrap();
        let data = b"manifest";
        let mut signature = p384_sign(&secret, data).unwrap();
        let last = signature.pop().unwrap();
        signature.push(if last == 'A' { 'B' } else { 'A' });
        assert!(p384_verify(&key, data, &signature).is_err());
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
