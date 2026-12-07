# Sweet IME v2.0.0 prototype: out-of-process core

This branch is a prototype of the v2.0.0 security architecture. It is not a
release and is not wired into the default install.

## What is here

| Crate | Role |
|---|---|
| `crates/core-ipc` | Per-user local transport, request/response protocol, DACLs, token, server-image checks |
| `crates/core-server` | `sweet-core-server.exe`: owns the dictionary, user data and zenz |
| `crates/core-client` | `RemoteConverter`, used by the TSF when remote mode is on |
| `crates/engine` | `ConverterApi` trait, history encryption, trusted-input sidecars |

The TSF still owns the composition UI. Every dictionary/zenz call goes to the
core server when remote mode is enabled; the host application no longer parses
external inputs.

## How to run the prototype

```powershell
cargo build -p sweet-core-server
# Start the core next to the TSF core and point the TSF at it:
$env:SWEET_IME_CORE = "remote"
$env:SWEET_IME_CORE_SERVER = "C:\path\to\sweet-core-server.exe"
```

`SWEET_IME_CORE=remote` makes `crates/tsf` use `RemoteConverter`. The default is
still the in-process converter, so an existing install keeps working. The
installer build (`scripts/build.ps1`) stages `sweet-core-server.exe` in `dist\`;
the TSF finds it next to the core DLL or in the install root.

The core server writes `%LOCALAPPDATA%\SweetIME\core-endpoint.json` (mode 0600
on Unix) and a `core.lock` file that keeps one server per user. On Windows the
pipe name is derived from the user SID, so an AppContainer TSF can find it
without reading the medium-IL endpoint file.

## Transport security

- Windows: named pipe. The DACL grants the current user, SYSTEM,
  Administrators and `ALL APPLICATION PACKAGES`, with a low-integrity label.
  This is the Mozc-style ACL that lets a WAI / UWP / AppContainer host connect.
- Unix: local socket. The server checks the peer effective UID with
  `SO_PEERCRED`; Linux also compares `/proc/<pid>/exe` with the expected server.
- Windows: the client asks the OS for the pipe server PID and compares the
  process image with the expected server path.
- Requests are one connection each, length-prefixed JSON, at most 1 MiB.
- The server holds an exclusive lock file; a second server exits.
- The endpoint file contains the token and server path. On Windows the token is
  a SHA-256 of `SweetIME.Core` + the user SID; on Unix it is 128 random bits.

Windows named-pipe I/O is blocking; the 5 second budget is enforced by the
nonblocking loops on Unix. The DACL and the one-user lock are the current
boundary. A follow-up should use overlapped I/O and a hard timeout on Windows.

## History encryption

`UserHistory` now saves through `user_file::write_protected`:

- Windows: DPAPI (`CryptProtectData`) with the existing entropy.
- macOS: the login keychain key and ChaCha20-Poly1305.
- Linux: the Secret Service key and ChaCha20-Poly1305.
- Android: the app-private plain file (Android Keystore is future work).

The file header is still `SWEETIME\0ENC`, format 1. `user_file::read` already
decrypts it. Debug builds fall back to plain text when no keychain is available
so tests run headless; release builds fail closed. As Mozc's design doc says,
this protects backups and casual copies, not a process running as the same user.

## Trusted external inputs

`crates/engine/src/trust.rs` requires a `<file>.sha256` sidecar for external
dictionaries and zenz models in release builds. The settings app writes the
sidecar when it imports a dictionary; `swap_in` writes it for an activated
model. Debug builds and `SWEET_IME_ALLOW_UNTRUSTED=1` skip the check.

The existing system dictionary in Program Files keeps its current handling; the
sidecar requirement is for user-writable external inputs.

## Win32 App Isolation notes

- Full `appSilo` packaging of Sweet IME is not applicable: the TSF IME is an
  in-proc COM DLL loaded into other apps. WAI isolates packaged apps, not a DLL.
- This prototype makes the **core** reachable from a WAI / AppContainer host:
  the pipe DACL includes `ALL APPLICATION PACKAGES` and the low-integrity
  label, and the TSF can compute the pipe name from the user SID.
- A WAI-hosted TSF cannot spawn a medium-IL server (an AppContainer can only
  create AppContainer children). Install/start `sweet-core-server --serve` at
  login with a medium-IL startup task or Run key. Desktop apps can still spawn
  it on demand. When the core is unavailable inside an AppContainer, the TSF
  stays read-only (no conversion) instead of falling back to a per-app
  in-process core in the virtualized AppData store.
- Third-party IMEs must be Authenticode-signed to run in Windows apps; the
  existing M-1 finding is a prerequisite for testing this in a WAI host.
- Phase 2 (per-app AppContainer core with inherited stdio, or a medium-IL
  broker) is not implemented.

## Tests

```powershell
cargo test -p sweet-core-ipc
cargo test -p sweet-engine --lib -- --test-threads=1
cargo run -p sweet-core-client --example smoke   # needs SWEET_IME_DICT/data/system.dict
```

The engine tests cover the DPAPI round trip on Windows; the IPC test covers the
per-user transport and the server-image check.

## Known limitations

- Remote mode is opt-in and only wired into the Windows TSF. fcitx5, macOS and
  Android still use the in-process converter.
- The wire protocol has no cancellation token; live conversion over IPC runs to
  completion.
- One connection per request; no persistent multiplexed pipe.
- The settings UI does not yet show or manage sidecars.
- The server is not installed as a login task by the installer; that is the next
  step for WAI hosts.
- Existing external dictionaries and models without sidecars must be re-imported
  for a release build.
