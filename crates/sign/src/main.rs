//! Signs release manifests with ML-DSA-65.
//!
//! The release workflow writes the seed secret to a temporary file and runs
//! `sweet-sign sign <seed-file> <input> <output>`; the key never appears in
//! the command line.

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use zeroize::Zeroizing;

use sweet_sign::{
    decode_p384_public_key, decode_public_key, decode_seed, generate_seed, p384_generate,
    p384_public_key, p384_sign, p384_verify, public_key_for_seed, seed_b64, sign, verify,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sweet-sign: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("keygen") => {
            let (Some(seed_out), Some(pub_out)) = (args.get(1), args.get(2)) else {
                return Err("usage: sweet-sign keygen <seed-out> <pubkey-out>".into());
            };
            let seed = Zeroizing::new(generate_seed());
            let b64 = Zeroizing::new(seed_b64(&seed));
            write_secret(Path::new(seed_out), &b64)?;
            std::fs::write(pub_out, public_key_for_seed(&seed))
                .map_err(|e| format!("{pub_out}: {e}"))?;
            println!("wrote {seed_out} and {pub_out}");
            Ok(())
        }
        Some("pubkey") => {
            let (Some(seed_in), Some(pub_out)) = (args.get(1), args.get(2)) else {
                return Err("usage: sweet-sign pubkey <seed-file> <pubkey-out>".into());
            };
            let seed = Zeroizing::new(read_seed(seed_in)?);
            std::fs::write(pub_out, public_key_for_seed(&seed))
                .map_err(|e| format!("{pub_out}: {e}"))?;
            Ok(())
        }
        Some("sign") => {
            let (Some(seed_in), Some(input), Some(output)) =
                (args.get(1), args.get(2), args.get(3))
            else {
                return Err("usage: sweet-sign sign <seed-file> <input> <output>".into());
            };
            let seed = Zeroizing::new(read_seed(seed_in)?);
            let data = std::fs::read(input).map_err(|e| format!("{input}: {e}"))?;
            std::fs::write(output, sign(&seed, &data)).map_err(|e| format!("{output}: {e}"))?;
            Ok(())
        }
        Some("verify") => {
            let (Some(key_in), Some(input), Some(signature_in)) =
                (args.get(1), args.get(2), args.get(3))
            else {
                return Err("usage: sweet-sign verify <pubkey-file> <input> <signature>".into());
            };
            let key = std::fs::read_to_string(key_in).map_err(|e| format!("{key_in}: {e}"))?;
            let key = decode_public_key(&key)?;
            let data = std::fs::read(input).map_err(|e| format!("{input}: {e}"))?;
            let signature = std::fs::read_to_string(signature_in)
                .map_err(|e| format!("{signature_in}: {e}"))?;
            verify(&key, &data, &signature)?;
            println!("signature matches");
            Ok(())
        }
        Some("p384-keygen") => {
            let (Some(secret_out), Some(pub_out)) = (args.get(1), args.get(2)) else {
                return Err("usage: sweet-sign p384-keygen <secret-out> <pubkey-out>".into());
            };
            let (secret, public) = p384_generate();
            let secret = Zeroizing::new(secret);
            write_secret(Path::new(secret_out), &secret)?;
            std::fs::write(pub_out, public).map_err(|e| format!("{pub_out}: {e}"))?;
            println!("wrote {secret_out} and {pub_out}");
            Ok(())
        }
        Some("p384-pubkey") => {
            let (Some(secret_in), Some(pub_out)) = (args.get(1), args.get(2)) else {
                return Err("usage: sweet-sign p384-pubkey <secret-file> <pubkey-out>".into());
            };
            let secret = Zeroizing::new(
                std::fs::read_to_string(secret_in).map_err(|e| format!("{secret_in}: {e}"))?,
            );
            let public = p384_public_key(&secret)?;
            std::fs::write(pub_out, public).map_err(|e| format!("{pub_out}: {e}"))?;
            Ok(())
        }
        Some("p384-sign") => {
            let (Some(secret_in), Some(input), Some(output)) =
                (args.get(1), args.get(2), args.get(3))
            else {
                return Err("usage: sweet-sign p384-sign <secret-file> <input> <output>".into());
            };
            let secret = Zeroizing::new(
                std::fs::read_to_string(secret_in).map_err(|e| format!("{secret_in}: {e}"))?,
            );
            let data = std::fs::read(input).map_err(|e| format!("{input}: {e}"))?;
            std::fs::write(output, p384_sign(&secret, &data)?)
                .map_err(|e| format!("{output}: {e}"))?;
            Ok(())
        }
        Some("p384-verify") => {
            let (Some(key_in), Some(input), Some(signature_in)) =
                (args.get(1), args.get(2), args.get(3))
            else {
                return Err(
                    "usage: sweet-sign p384-verify <pubkey-file> <input> <signature>".into(),
                );
            };
            let key = std::fs::read_to_string(key_in).map_err(|e| format!("{key_in}: {e}"))?;
            let key = decode_p384_public_key(&key)?;
            let data = std::fs::read(input).map_err(|e| format!("{input}: {e}"))?;
            let signature = std::fs::read_to_string(signature_in)
                .map_err(|e| format!("{signature_in}: {e}"))?;
            p384_verify(&key, &data, &signature)?;
            println!("signature matches");
            Ok(())
        }
        Some(other) => Err(format!("unknown command {other}")),
        None => Err("usage: sweet-sign <keygen|pubkey|sign|verify|p384-...> ...".into()),
    }
}

fn read_seed(path: &str) -> Result<[u8; 32], String> {
    let text = Zeroizing::new(std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?);
    decode_seed(&text)
}

fn write_secret(path: &Path, text: &str) -> Result<(), String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(text.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_secret_refuses_to_overwrite_existing_file() {
        let dir = std::env::temp_dir().join(format!("sweet-sign-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("secret.key");
        let _ = std::fs::remove_file(&path);
        write_secret(&path, "first").unwrap();
        assert!(write_secret(&path, "second").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
