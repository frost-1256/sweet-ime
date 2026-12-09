# Sweet IME out-of-process sandboxed core (v2 architecture)

This document describes the out-of-process sandboxed conversion core across
Windows, Linux, and macOS.

On Windows, `scripts\build.ps1` defaults to the **hardened AppContainer** build
(`out\SweetIME-Setup.exe`; `core-mode.txt = wai` is retained as the legacy mode
token for compatibility). This uses a standalone Win32 AppContainer with
zero capabilities and Win32 process mitigation policies, not MSIX Win32 App
Isolation (`appSilo`). Pass `-NoWai` to build the non-AppContainer medium-IL
installer (`out\SweetIME-Setup-NoWai.exe`, `core-mode.txt = remote`). On Linux
(fcitx5 / IBus) and macOS (IMK), the frontends default to spawning a private
sandboxed `sweet-core-server --stdio` child over an unnamed `AF_UNIX`
`socketpair`.

| Build | Core | Command |
|---|---|---|
| AppContainer (default) | medium-IL `sweet-core-broker.exe` + AppContainer `sweet-core-server.exe --stdio` | `scripts\build.ps1` → `out\SweetIME-Setup.exe` |
| Medium-IL (`-NoWai`) | medium-IL `sweet-core-server.exe` | `scripts\build.ps1 -NoWai` → `out\SweetIME-Setup-NoWai.exe` |

Both installers ship both server binaries; `core-mode.txt` (or
`SWEET_IME_CORE=remote|wai`) selects the mode. The installer registers the
selected core (WAI-free server or WAI broker) to start at sign-in, stops the
running core before an upgrade or uninstall, and removes the sign-in entry on
uninstall.

## What is here

| Crate | Role |
|---|---|
| `crates/core-ipc` | Per-user local transport, request/response protocol, DACLs / `SO_PEERCRED` + image checks, timeouts, and unified OS sandboxing (`sandbox.rs`: Windows AppContainer, Linux Landlock+seccomp, macOS Seatbelt) |
| `crates/core-server` | `sweet-core-server`: owns the dictionary, user data and zenz; AppContainer (`--stdio`) on Windows, Landlock + seccomp-BPF on Linux, Seatbelt on macOS |
| `crates/core-broker` | Windows AppContainer broker: medium-IL broker that owns the pipe and forwards framed requests to the AppContainer core |
| `crates/core-client` | `RemoteConverter`, used by Windows TSF, Linux fcitx5/IBus, and macOS InputMethodKit |
| `crates/engine` | `ConverterApi` trait, history encryption, trusted-input sidecars |

The TSF still owns the composition UI. Every dictionary/zenz call goes to the
core when remote mode is enabled; the host application no longer parses
external inputs.

## How to run the prototype

WAI-free:

```powershell
cargo build -p sweet-core-server
$env:SWEET_IME_CORE = "remote"
$env:SWEET_IME_CORE_SERVER = "C:\path\to\sweet-core-server.exe"
```

WAI:

```powershell
cargo build -p sweet-core-broker -p sweet-core-server
$env:SWEET_IME_CORE = "wai"
$env:SWEET_IME_CORE_SERVER = "C:\path\to\sweet-core-broker.exe"
# Development only: the broker normally finds the core next to itself.
$env:SWEET_IME_CORE_BINARY = "C:\ProgramData\SweetIME\sweet-core-server.exe"
```

The default is still the in-process converter when neither the environment
variable nor `core-mode.txt` is present, so an existing install keeps working.
The installer build (`scripts/build.ps1`) stages `sweet-core-server.exe`,
`sweet-core-broker.exe` and `core-mode.txt` in `dist\`; the TSF finds them next
to the core DLL or in the install root.

## Linux (fcitx5 / IBus) and macOS sandboxing (#306)

Both Linux frontends (`crates/fcitx5` shared by fcitx5 and IBus) and the macOS
InputMethodKit bridge (`crates/macos`) spawn a private child
`sweet-core-server --stdio` over an unnamed `AF_UNIX` `socketpair` whenever the
binary is installed alongside them (set `SWEET_IME_CORE=inproc` to force
in-process execution, `SWEET_IME_CORE=serve` for the shared per-user listening
socket, or `SWEET_IME_CORE=remote` to require the sandboxed core without
fallback).

Using a private `socketpair` means no listening socket is exposed to other
same-user processes, the persistent connection avoids per-keystroke connect
handshakes, and the child exits immediately on EOF if the frontend exits.

Before loading the dictionary, neural model, or user files, `sweet-core-server`
warms any cached user-data key from Secret Service / Login Keychain and locks
itself down via the shared `crates/core-ipc/src/sandbox.rs` module (which also
owns Windows AppContainer launching, process mitigation policies, and token
checks):

- **Linux (`x86_64` / `aarch64`)**:
  - `RLIMIT_CORE = 0`, `PR_SET_DUMPABLE(0)` (blocks core dumps and same-user
    `ptrace` attachment), and `PR_SET_NO_NEW_PRIVS`.
  - **Landlock LSM** (kernel 5.13+, ABI v1–v4): read-only access to the
    dictionary, model, `data_dir` (in default `--stdio` mode), and
    external-dictionary directories plus CPU/mem procfs files; read-write
    access only to Sweet IME's `config_dir` (for atomic `history.tsv` writes),
    `zenz_cache_dir`, and `core-server.log` (or `data_dir` in `--serve` mode);
    TCP bind/connect blocked on ABI v4+. Older kernels log a note and still
    apply seccomp.
  - **seccomp-BPF** (installed across all threads with
    `SECCOMP_FILTER_FLAG_TSYNC`): validates `AUDIT_ARCH_*` and returns `EPERM`
    for `execve`/`execveat`, `fork`/`vfork`, `ptrace`, `mount`,
    `unshare`/`setns`, `bpf`, `io_uring_setup`/`enter`/`register`,
    `userfaultfd`, module/kexec loading, and `process_vm_*`. In default
    `--stdio` mode it denies `socket`/`socketpair`/`bind`/`listen`/`accept`/
    `accept4`/`connect` unconditionally (even `AF_UNIX`); in `--serve` mode it
    allows `socket(AF_UNIX)` only.
  - In `--serve` mode, IPC uses Linux abstract namespace sockets with
    `SO_PEERCRED` UID + `/proc/<pid>/exe` image verification and
    `SO_RCVTIMEO`/`SO_SNDTIMEO`.
- **macOS (`arm64` / `x86_64`)**:
  - `RLIMIT_CORE = 0` and **Seatbelt** (`sandbox_init`) with a deny-default
    SBPL profile allowing only Sweet IME's declared dictionary/config/data/cache
    paths and system runtime libraries, while denying `process-exec*`,
    unrelated filesystem access, and **all** `network-*` operations in default
    `--stdio` mode (only `--serve` mode permits local Unix domain sockets).
  - In `--serve` mode, client verification checks peer UID and executable path
    via `proc_pidpath`, with `SO_RCVTIMEO`/`SO_SNDTIMEO` deadlines.

## WAI-free lifecycle

The WAI-free installer writes `HKLM\...\Run\SweetIMECore` to start
`sweet-core-server.exe --serve` at sign-in. The process runs as the signed-in
user at medium IL; elevated apps connect to that core instead of starting an
administrator-rights copy of the parser.

- If the core is not running yet (first keypress after sign-in), a medium-IL
  host starts it and waits up to five seconds.
- Only one core runs per user. A duplicate start exits before loading the
  dictionary or the model; the existing core answers instead.
- An elevated host does not start the core itself. It waits for the login core
  and otherwise falls back to the in-process converter.
- `sweet-core-server --shutdown` asks the running core to exit and waits for
  its pipe. The installer uses it before replacing or removing files.
- On first use after an update, the client compares the `Hello` version with
  its own. A stale core is stopped and replaced, so the new dictionary and
  engine take effect without signing out.
- The settings app shows the core version and whether it is running, and points
  at `%LOCALAPPDATA%\SweetIME\core-server.log` when it is not.
- After a crash or a manual shutdown, the next request reconnects and starts a
  new core.

## UWP and other AppContainer hosts

UWP apps load the TSF IME DLL into their own AppContainer. The WAI-free core
pipe deliberately does **not** grant `ALL APPLICATION PACKAGES`, so a UWP host
cannot use it. Use the WAI build:

- The WAI broker owns the pipe with `ALL APPLICATION PACKAGES` and a
  low-integrity label, so the UWP TSF can connect while the dictionary and
  model stay in the separate AppContainer core.
- The installer grants `ALL APPLICATION PACKAGES` read/execute on the install
  directory, so the AppContainer host can load the TSF DLL and read the
  dictionary.
- An AppContainer host may not be allowed to open the medium-IL broker process
  for the image check. The client falls back to the pipe DACL only when the
  image is unreadable; a readable but mismatched image is rejected. This is
  still a weaker identity check than on the desktop and is a prototype
  trade-off.
- The broker rejects `Shutdown`, `Learn`, `NoteTypedWord`, `ApplyOptions`, and
  `ReleaseMemory` from AppContainer clients. AppContainer clients are strictly
  read-only (conversion, metadata queries, and own-nonce `Cancel`).
- The WAI named-pipe DACL grants `ALL APPLICATION PACKAGES` only client
  read/write rights (`0x0012019b`, excluding `FILE_CREATE_PIPE_INSTANCE`,
  `WRITE_DAC`, and `WRITE_OWNER`) so a rogue AppContainer cannot register a
  competing pipe instance (MITM) or modify the DACL. Clients connect with
  `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION` so a rogue pipe server
  cannot impersonate an elevated client's token.
- The client always verifies the server image against its own installed
  `server_path`, never trusting the `server` field from `core-endpoint.json`.
- Both `sweet-core-broker` and `sweet-core-server --serve` offload per-client
  `receive()` reads off the accept loop into bounded reader slots (with a
  separate cap for AppContainer clients in the broker so a UWP connection flood
  cannot starve desktop apps), and `sweet-core-server` validates and clamps
  request sizes/boundaries before touching the dictionary or neural reranker.
- `GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT` is already registered, and the candidate
  window is owned by the host window (`ITfContextView::GetWnd`).

A third-party IME must be Authenticode-signed to run in Windows apps. The
prototype is unsigned (the M-1 finding), so UWP testing needs a trusted
code-signing certificate (a self-signed one can be tried in a VM). Without it,
Windows may block the IME before the broker is reached. On the test VM the
unsigned WAI build did load in the Settings app and produced Japanese
candidates; signing is still required for distribution and may be enforced by
other Windows policies.

## Password fields and the lock screen

The TSF checks the field before taking a key:

- `IS_PASSWORD` and the numeric/alphanumeric PIN input scopes, plus classic
  `Edit` / `RichEdit` controls with `ES_PASSWORD` or `EM_GETPASSWORDCHAR`, pass
  keys straight through. Nothing is composed, shown in the candidate window,
  learned, or sent as feedback.
- Chromium reports `<input type="password">` as `IS_PRIVATE`, not
  `IS_PASSWORD`, and marks the focused TSF document with
  `GUID_COMPARTMENT_KEYBOARD_DISABLED` and `GUID_COMPARTMENT_EMPTYCONTEXT`.
  The service follows document focus with `ITfThreadMgrEventSink` and
  `ITfThreadMgr::GetFocus()->GetTop()`, reads
  `GUID_COMPARTMENT_KEYBOARD_DISABLED` from that context, and advises
  `ITfCompartmentEventSink` so a composition ends as soon as the disabled
  document takes focus. This covers Chrome, Edge and Electron.
  `GUID_COMPARTMENT_EMPTYCONTEXT` is logged but is not a password signal by
  itself: Windows 11 UWP fields also set it while they are empty.
- `IS_PRIVATE` (a private browser window) is different: Japanese conversion
  still works, but nothing is learned or reported.
- The lock screen, sign-in UI, UAC and other secure desktops are detected from
  the foreground process (`LockApp.exe`, `LogonUI.exe`, `consent.exe`,
  `winlogon.exe`, `CredentialUIBroker.exe`). The service takes no keys and does
  not load the dictionary or model when activated there.

The input-scope lookup runs in a synchronous edit session with a short cache.
For hosts that expose neither an input scope nor context compartments, a
Chromium-family window is probed through UI Automation's
`UIA_IsPasswordPropertyId` on a dedicated MTA worker thread. The TSF thread
reads the cached answer and never calls UIA itself. A custom control that hides
its password state from all of these signals cannot be recognized; the first
key after a focus change can race the lookup on hosts that change fields
without a layout notification.

## WAI mode

The broker starts `sweet-core-server.exe --stdio` via
`crates/core-ipc/src/sandbox.rs` with:
- `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` for the `SweetIME.Core`
  AppContainer profile (zero capabilities),
- `PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY` enabling Win32k system-call
  disable, ACG (`PROHIBIT_DYNAMIC_CODE`), strict handle checks, extension-point
  and non-system font disable, and no remote / low-integrity image loads,
- `PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY` (`CHILD_PROCESS_RESTRICTED`,
  launched with `DETACHED_PROCESS` so no `conhost.exe` is spawned),
- safe `CommandLineToArgvW` quoting and a kill-on-close Job object.

It grants the package SID read/write access to `%APPDATA%\SweetIME` (for atomic
writes of `history.tsv`), `%LOCALAPPDATA%\SweetIME\cache`, and the pre-created
`%LOCALAPPDATA%\SweetIME\core-server.log` file, while keeping
`%LOCALAPPDATA%\SweetIME` itself and external dictionaries read-only so the
sandboxed parser cannot modify `core-endpoint.json`, `core.lock`, `zenz.swz`,
or `core-broker.log`. Dictionary files in Program Files stay read-only and are
not ACL-modified.

The core sees only:
- the dictionary (read-only, Program Files),
- the user data/config directories it was granted,
- the inherited stdin/stdout pipes.

It has no named pipe, no network, and no UI. The broker never parses
dictionary/model data; it only forwards frames.

A WAI-hosted TSF cannot spawn a medium-IL broker (an AppContainer can only
create AppContainer children). Start `sweet-core-broker.exe` at login with a
medium-IL startup task or Run key. Desktop apps can still spawn it on demand.
After an update, the installer starts the selected core from its unelevated
parent, so a UWP host works immediately instead of only after the next sign-in.
An install that is already elevated has no such parent; the Run key starts the
core at the next sign-in.
When the core is unavailable inside an AppContainer, the TSF stays read-only
(no conversion) instead of falling back to a per-app in-process core in the
virtualized AppData store.

## Transport security

- Windows: named pipe. The WAI-free server's DACL grants the current user,
  SYSTEM and Administrators at the default integrity level. The WAI broker
  also grants `ALL APPLICATION PACKAGES` with a low-integrity label, which lets
  a WAI / UWP / AppContainer host connect.
- Unix: local socket. The server checks the peer effective UID with
  `SO_PEERCRED`; Linux also compares `/proc/<pid>/exe` with the expected server.
- Windows: the client asks the OS for the pipe server PID and compares the
  process image with the expected server path.
- Requests are one connection each, length-prefixed JSON, at most 1 MiB.
- The server/broker holds an exclusive lock file; a second one exits.
- The endpoint file contains the token and server path. On Windows the token is
  a SHA-256 of `SweetIME.Core` + the user SID; on Unix it is 128 random bits.

The server and broker wrap each blocking step in a hard deadline. Windows
named pipes use overlapped I/O, so `deadline_handle` calls `CancelIoEx` on the
pipe handle; anonymous pipes use `deadline_after` and `CancelSynchronousIo`.
A client has 2 seconds to send a request, an operation has 5 seconds, and the
client cancels after 6 seconds. A timed-out broker core is killed and restarted;
a timed-out client connection is dropped. The old `WouldBlock` retry loop
remains for nonblocking transports. The DACL and the one-user lock are still
the boundary.

## History encryption

`UserHistory` now saves through `user_file::write_protected`:

- Windows: DPAPI (`CryptProtectData`) with the existing entropy.
- macOS: the login keychain key and ChaCha20-Poly1305.
- Linux: the Secret Service key and ChaCha20-Poly1305.
- Android: the app-private plain file (Android Keystore is future work).

The file header is still `SWEETIME\0ENC`, format 1. `user_file::read` already
decrypts it. On macOS and Linux, `warm_key_store()` fetches or creates the
random 32-byte key in the login keychain / unlocked Secret Service before the
core enters its OS sandbox. Debug builds fall back to plain text when no
keychain is available so tests run headless; release builds fail closed and log
`key_store=unavailable` in `core-server.log`. As Mozc's design doc says, this
protects backups and casual copies, not a process running as the same user.

## Integrity sidecars for external inputs

`crates/engine/src/trust.rs` checks `<file>.sha256` sidecars for user-imported
external dictionaries and zenz models whenever a sidecar is present, rejecting
corrupted or mismatched files. The settings app writes the sidecar when it
imports a dictionary; `swap_in` and `get-zenz.ps1` write it for activated
models. Pre-upgrade files without a sidecar remain readable unless
`SWEET_IME_REQUIRE_SIDECAR=1` is set. Note that a sidecar in a user-writable
directory protects against accidental corruption/truncation rather than a
same-user attacker.

The existing system dictionary in Program Files keeps its current handling; the
sidecar requirement is for user-writable external inputs.

## Why standalone AppContainer (not MSIX Win32 App Isolation / `appSilo`)

- Full Win32 App Isolation (`appSilo` MSIX packaging) does not apply to Sweet
  IME: the TSF IME is an in-proc COM DLL loaded into other apps, and `appSilo`
  isolates packaged apps, not an in-proc DLL.
- Instead, the default Windows build uses a standalone Win32 AppContainer
  (`CreateAppContainerProfile`, zero capabilities, Win32k syscall disable, ACG,
  child-process restriction, kill-on-close Job object) for
  `sweet-core-server.exe --stdio`. The broker remains medium-IL by design so it
  can own the pipe that desktop and UWP/AppContainer TSF hosts reach.
- An AppContainer / UWP-hosted TSF connects to the broker through the
  AppContainer-compatible pipe while the dictionary and neural parser stay
  isolated in the `SweetIME.Core` AppContainer.
- Third-party IMEs must be Authenticode-signed to run in packaged Windows apps;
  the existing M-1 finding is a prerequisite for testing in packaged UWP hosts.
- Full MSIX `appSilo` packaging for the settings/companion app is out of scope.

## Tests

```powershell
cargo test -p sweet-core-ipc
cargo test -p sweet-engine --lib -- --test-threads=1
cargo run -p sweet-core-client --example smoke   # needs SWEET_IME_DICT/data/system.dict
sweet-core-server.exe --shutdown                 # stop the per-user core
```

The engine tests cover the DPAPI round trip on Windows; the IPC test covers the
per-user transport and the server-image check. Both modes were exercised with
the smoke example: conversion and learning work through the medium-IL core and
through the broker + AppContainer core. `--shutdown`, the sign-in command
selection and the WAI-free pipe DACL were also checked manually. The TSF
harness covers password-field pass-through and private-field conversion, and
the TSF unit tests cover the scope classification and lock-screen process list.

## Known limitations

- Android still uses the in-process converter inside the Android app sandbox;
  Windows, Linux (fcitx5 / IBus), and macOS use the out-of-process sandboxed
  core.
- A non-elevated desktop app still falls back to the in-process converter if
  the core cannot be started (for example, a broken installation). The
  settings app shows that the core is stopped.
- The uninstaller force-stops other users' cores with `taskkill /F`; their
  pending history is not flushed.
- A same-user medium-IL process can still squat the broker pipe before the
  broker starts for an AppContainer client. The fallback is only used when the
  image is unreadable; a readable mismatch is rejected, and the pipe DACL
  (`0x0012019b`) prevents AppContainer clients from creating competing pipe
  instances.
- Windows named-pipe clients use one connection per request; Linux and macOS
  frontends use a persistent private `socketpair`.
- Because `history.tsv` is atomically renamed inside `config_dir`, the core
  still has read-write access to `config_dir` (while `data_dir` itself is
  read-only in `--stdio` mode, with RW narrowed to `zenz_cache_dir` and
  `core-server.log`).
- WAI-host UWP distribution still requires an Authenticode signature (M-1); the
  broker sign-in entry is registered by the default WAI installer, and UWP
  clients are restricted to read-only conversion + own-nonce `Cancel`.
