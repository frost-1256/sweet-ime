# Security policy

## Supported versions

Security fixes go to the latest release on `main` and the current pre-release
on `develop`. Older releases may not receive fixes.

## Reporting a vulnerability

Please report privately through GitHub Security Advisories:

https://github.com/frost-1256/sweet-ime/security/advisories/new

Do not open a public issue for an unfixed vulnerability. Include the version,
the platform, and reproduction steps. We aim to acknowledge within 7 days.

## Verifying a release

Every release publishes `SHA256SUMS`, an Ed25519 signature `SHA256SUMS.sig`,
a keyless Sigstore bundle `SHA256SUMS.bundle`, and a GitHub build provenance
attestation. The first line of `SHA256SUMS` names its release tag
(`# sweet-ime-release vX.Y.Z`), so an older signed list cannot be reused for a
newer release. The settings app verifies the signature and tag with the public
key compiled into the binary before launching an installer or archive.

```sh
gh attestation verify SweetIME-Setup.exe --repo frost-1256/sweet-ime

cosign verify-blob \
  --bundle SHA256SUMS.bundle \
  --certificate-identity-regexp 'https://github.com/frost-1256/sweet-ime/.github/workflows/.*' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  SHA256SUMS
```

The Ed25519 public key is the repository variable
`SWEET_IME_MANIFEST_PUBKEY`. Maintainers sign `SHA256SUMS` in the release
workflow with `SWEET_IME_SIGNING_KEY`; the private key never enters the build
steps.

### Signing key

```sh
openssl genpkey -algorithm ED25519 -out sweet-ime-signing.pem
openssl pkey -in sweet-ime-signing.pem -pubout -outform DER | tail -c 32 | base64 -w0
```

Store the PEM in the `SWEET_IME_SIGNING_KEY` secret and the base64 output in
the `SWEET_IME_MANIFEST_PUBKEY` repository variable. Enable the variable only
after the release containing `SHA256SUMS` is published: builds with the key
refuse releases without a signed manifest. For a local release, sign with:

```sh
openssl pkeyutl -sign -rawin -inkey sweet-ime-signing.pem -in SHA256SUMS -out SHA256SUMS.sig.bin
base64 -w0 SHA256SUMS.sig.bin > SHA256SUMS.sig
```

Keep the private key offline or in a protected secret, and rotate it if it may
have leaked.

## Limits without paid code-signing certificates

Windows Authenticode and Apple Developer ID / notarization are not used. The
signed manifest and the APK's own release signature are the trust anchors.
Windows UAC and macOS Gatekeeper may still show an "unknown publisher" or
first-launch warning; verify the checksums above before allowing the app.
