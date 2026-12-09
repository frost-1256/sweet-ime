//! Hybrid release-manifest signatures for Sweet IME.
//!
//! P-384 ECDSA is the classical half; ML-DSA-65 (FIPS 204) is the
//! post-quantum half. New clients require both when both public keys are
//! compiled in, so a break in either family alone cannot forge an update.
//! ML-DSA uses libcrux, whose field arithmetic, NTT polynomial arithmetic and
//! serialization are formally verified with hax/F*.

use base64::Engine as _;
use libcrux_ml_dsa::ml_dsa_65;
use libcrux_ml_dsa::ml_dsa_65::{MLDSA65Signature, MLDSA65VerificationKey};
use p384::ecdsa::signature::{Signer as P384Signer, Verifier as P384Verifier};
use p384::ecdsa::{
    Signature as P384Signature, SigningKey as P384SigningKey, VerifyingKey as P384VerifyingKey,
};
use p384::elliptic_curve::Generate as P384Generate;
use zeroize::Zeroizing;

const B64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

/// ML-DSA-65 public key and signature sizes from FIPS 204.
const MLDSA_PUBLIC_KEY_BYTES: usize = 1952;
const MLDSA_SIGNATURE_BYTES: usize = 3309;

/// Encodes a verifying key as base64 (the repository variable form).
pub fn public_key_b64(key: &MLDSA65VerificationKey) -> String {
    B64.encode(key.as_ref())
}

/// Decodes a base64 ML-DSA-65 verifying key.
pub fn decode_public_key(text: &str) -> Result<MLDSA65VerificationKey, String> {
    let bytes = B64
        .decode(text.trim())
        .map_err(|e| format!("公開鍵を読めません: {e}"))?;
    let bytes: [u8; MLDSA_PUBLIC_KEY_BYTES] = bytes
        .try_into()
        .map_err(|_| "ML-DSA 公開鍵の長さが違います".to_string())?;
    Ok(MLDSA65VerificationKey::new(bytes))
}

/// Verifies a base64 ML-DSA-65 signature over `data`.
pub fn verify(
    public_key: &MLDSA65VerificationKey,
    data: &[u8],
    signature: &str,
) -> Result<(), String> {
    let bytes = B64
        .decode(signature.trim())
        .map_err(|e| format!("署名を読めません: {e}"))?;
    let bytes: [u8; MLDSA_SIGNATURE_BYTES] = bytes
        .try_into()
        .map_err(|_| "ML-DSA 署名の長さが違います".to_string())?;
    let signature = MLDSA65Signature::new(bytes);
    ml_dsa_65::verify(public_key, data, &[], &signature)
        .map_err(|_| "ML-DSA 署名が一致しません".to_string())
}

/// Signs `data` with a 32-byte seed and returns the base64 signature. The
/// empty context string matches the release verifier; the zero signing
/// randomness selects FIPS 204's deterministic variant.
pub fn sign(seed: &[u8; 32], data: &[u8]) -> String {
    let keypair = ml_dsa_65::generate_key_pair(*seed);
    let signature = ml_dsa_65::sign(&keypair.signing_key, data, &[], [0u8; 32])
        .expect("ML-DSA signing with a valid key cannot fail");
    B64.encode(signature.as_ref())
}

/// The base64 public key for a 32-byte seed.
pub fn public_key_for_seed(seed: &[u8; 32]) -> String {
    let keypair = ml_dsa_65::generate_key_pair(*seed);
    public_key_b64(&keypair.verification_key)
}

/// Generates a new 32-byte seed.
pub fn generate_seed() -> [u8; 32] {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).expect("system randomness");
    seed
}

/// Encodes a seed as base64 (the signing-key secret form).
pub fn seed_b64(seed: &[u8; 32]) -> String {
    B64.encode(seed)
}

/// Decodes a base64 32-byte seed.
pub fn decode_seed(text: &str) -> Result<[u8; 32], String> {
    let bytes = Zeroizing::new(
        B64.decode(text.trim())
            .map_err(|e| format!("署名鍵を読めません: {e}"))?,
    );
    bytes
        .as_slice()
        .try_into()
        .map_err(|_| "署名鍵の長さが違います".to_string())
}

/// The P-384 secret key is a 48-byte scalar; the public key is an
/// uncompressed SEC1 point (97 bytes).
pub const P384_SECRET_BYTES: usize = 48;
pub const P384_PUBLIC_KEY_BYTES: usize = 97;

/// Generates a P-384 key pair: the base64 secret scalar and the base64
/// uncompressed public point.
pub fn p384_generate() -> (String, String) {
    let key = P384SigningKey::generate();
    let raw_secret = Zeroizing::new(key.to_bytes());
    let secret = B64.encode(raw_secret.as_slice());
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
    if bytes.len() != P384_PUBLIC_KEY_BYTES || bytes.first().copied() != Some(0x04) {
        return Err("P-384 公開鍵が不正です".to_string());
    }
    P384VerifyingKey::from_sec1_bytes(&bytes).map_err(|_| "P-384 公開鍵が不正です".to_string())
}

/// Signs `data` with a base64 P-384 secret scalar and returns the base64
/// fixed-size signature (r || s), normalized to low-S. The signature uses the
/// curve's SHA-384 digest and RFC 6979 deterministic nonces.
pub fn p384_sign(secret: &str, data: &[u8]) -> Result<String, String> {
    let key = p384_signing_key(secret)?;
    let signature: P384Signature = key.sign(data);
    let signature = signature.normalize_s();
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
    let bytes = Zeroizing::new(
        B64.decode(secret.trim())
            .map_err(|e| format!("署名鍵を読めません: {e}"))?,
    );
    if bytes.len() != P384_SECRET_BYTES {
        return Err("P-384 署名鍵の長さが違います".to_string());
    }
    P384SigningKey::from_slice(&bytes).map_err(|_| "P-384 署名鍵が不正です".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed() -> [u8; 32] {
        [7u8; 32]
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

    #[test]
    fn p384_enforces_uncompressed_public_key_and_low_s() {
        use p384::elliptic_curve::scalar::IsHigh;
        let (secret, public) = p384_generate();
        let vk = decode_p384_public_key(&public).unwrap();
        let compressed = B64.encode(vk.to_sec1_point(true).as_ref());
        assert!(decode_p384_public_key(&compressed).is_err());

        for i in 0..16 {
            let msg = format!("manifest-{i}");
            let sig_b64 = p384_sign(&secret, msg.as_bytes()).unwrap();
            let sig_bytes = B64.decode(&sig_b64).unwrap();
            let sig = P384Signature::from_slice(&sig_bytes).unwrap();
            assert!(!bool::from(sig.s().is_high()));
            assert!(p384_verify(&vk, msg.as_bytes(), &sig_b64).is_ok());
        }
    }
}
