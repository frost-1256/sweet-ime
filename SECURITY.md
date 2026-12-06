# Security policy

## Supported versions

Security fixes go into `main` and ship in stable or pre-release builds from
that branch. Older releases may not receive fixes.

## Reporting a vulnerability

Please report privately through GitHub Security Advisories:

https://github.com/frost-1256/sweet-ime/security/advisories/new

Do not open a public issue for an unfixed vulnerability. Include the version,
the platform, and reproduction steps. We aim to acknowledge within 7 days.

## Verifying a release

Every release publishes `SHA256SUMS`, an Ed25519 signature `SHA256SUMS.sig`,
an ML-DSA-65 signature `SHA256SUMS.mldsa`, a keyless Sigstore bundle
`SHA256SUMS.bundle`, and a GitHub build provenance attestation. The first line
of `SHA256SUMS` names its release tag (`# sweet-ime-release vX.Y.Z`), so an
older signed list cannot be reused for a newer release.

New clients verify **both** the Ed25519 and ML-DSA-65 signatures over the same
`SHA256SUMS` before launching an installer or archive. The two signatures are a
hybrid: a break in either algorithm alone cannot forge an update. Builds
compiled without the ML-DSA public key (older releases) verify Ed25519 only.

```sh
gh attestation verify SweetIME-Setup.exe --repo frost-1256/sweet-ime

cosign verify-blob \
  --bundle SHA256SUMS.bundle \
  --certificate-identity-regexp 'https://github.com/frost-1256/sweet-ime/.github/workflows/.*' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  SHA256SUMS

printf '%s' "$SWEET_IME_MLDSA_PUBKEY" > mldsa.pub
cargo run --locked -p sweet-sign -- verify mldsa.pub SHA256SUMS SHA256SUMS.mldsa
```

The Ed25519 public key is the repository variable
`SWEET_IME_MANIFEST_PUBKEY`; the ML-DSA-65 public key is
`SWEET_IME_MLDSA_PUBKEY`. Maintainers sign `SHA256SUMS` in the release workflow
with `SWEET_IME_SIGNING_KEY` and `SWEET_IME_MLDSA_SIGNING_KEY`; the private
keys never enter the build steps.

### Signing keys

Ed25519:

```sh
openssl genpkey -algorithm ED25519 -out sweet-ime-signing.pem
openssl pkey -in sweet-ime-signing.pem -pubout -outform DER | tail -c 32 | base64 -w0
```

Store the PEM in the `SWEET_IME_SIGNING_KEY` secret and the base64 output in
the `SWEET_IME_MANIFEST_PUBKEY` repository variable. For a local release, sign
with:

```sh
openssl pkeyutl -sign -rawin -inkey sweet-ime-signing.pem -in SHA256SUMS -out SHA256SUMS.sig.bin
base64 -w0 SHA256SUMS.sig.bin > SHA256SUMS.sig
```

ML-DSA-65:

```sh
cargo run --locked -p sweet-sign -- keygen mldsa.seed mldsa.pub
```

`mldsa.seed` is the base64 32-byte seed: store it in the
`SWEET_IME_MLDSA_SIGNING_KEY` secret and keep it offline. `mldsa.pub` is the
base64 public key for the `SWEET_IME_MLDSA_PUBKEY` repository variable. For a
local release, sign with:

```sh
cargo run --locked -p sweet-sign -- sign mldsa.seed SHA256SUMS SHA256SUMS.mldsa
```

The `ml-dsa` implementation has not been independently audited. It is paired
with Ed25519 for that reason: an implementation bug that rejects good
signatures costs availability, while one that accepts bad ones still leaves
the Ed25519 signature to forge. The release workflow refuses to publish unless
both keys are configured.

Keep the private keys offline or in protected secrets, and rotate a key if it
may have leaked. Publish the next release with both signatures so existing
clients keep updating.

## Limits without paid code-signing certificates

Windows Authenticode and Apple Developer ID / notarization are not used. The
signed manifest and the APK's own release signature are the trust anchors.
Windows UAC and macOS Gatekeeper may still show an "unknown publisher" or
first-launch warning; verify the checksums above before allowing the app.
