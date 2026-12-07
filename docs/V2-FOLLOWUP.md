# Sweet IME v2.0.0 prototype: follow-up priorities

This memo records the known limitations of the WAI / remote core prototype and
the order in which to address them. It complements `docs/V2-PROTOTYPE.md`.

P0 items are release blockers for a WAI build that is distributed beyond the
test VM. P1 items are quality work. P2 items are roadmap work and are out of
scope for the Windows v2 prototype.

The target release after the P0 items is `v2.0.0-wai-prototype.1`, a
pre-release. See the release milestone section below.

## Priority summary

| Priority | Item | Area | Status |
|---|---|---|---|
| P0 | Chrome / Electron password fields | TSF input gate | Done (VM validated) |
| P0 | IPC hard timeout and broker liveness | core-ipc / broker | Open |
| P0 | AppContainer trust boundary | core-client / broker | Open |
| P0 | Multi-user uninstall and file replacement | installer | Open |
| P1 | Cancellation for live conversion | core-ipc / core | Open |
| P1 | Persistent connection / multiplexing | core-ipc / client | Measure first |
| P2 | Remote core on fcitx5 / IBus, macOS, Android | platform frontends | Roadmap |
| P2 | MSIX appSilo for the settings app | packaging | Optional |

## P0: release blockers

### 1. Chrome / Electron password fields

**Symptom.** In a Chromium password field, Sweet IME starts a composition and
shows candidates instead of passing keys through.

**Cause.** Chromium creates a separate TSF document per `TextInputType`. For
`TEXT_INPUT_TYPE_PASSWORD`, `TSFBridgeImpl::InitializeDisabledContext` sets
`GUID_COMPARTMENT_KEYBOARD_DISABLED` and `GUID_COMPARTMENT_EMPTYCONTEXT` on the
password document's context. The input-scope property and the Win32 edit style
are not reliable on the Chromium key path.

**Fix direction.**

- Read the compartments from the document that
  `ITfThreadMgr::GetFocus()->GetTop()` returns, not only from the context passed
  to a key callback. Chromium may deliver the key with the previous or a null
  context.
- Advise `ITfCompartmentEventSink` on both compartments for the focused context,
  so a change hides an existing composition immediately.
- Keep the UIA `IsPassword` check as a cached, off-thread fallback for hosts that
  do not expose context compartments. Never call UIA on the TSF thread.
- Reset the cache on focus and compartment changes.

**Acceptance.**

- Chrome and Electron password fields: typing produces dots and no composition,
  candidates, learning, or feedback.
- Chrome normal fields still convert and show candidates.
- Firefox and Win32 `ES_PASSWORD` / `EM_GETPASSWORDCHAR` fields do not regress.
- Private fields still convert without learning.
- Lock screen, sign-in, UAC, and secure desktops still pass keys through.

**Validation note.** A previous VM test may have run an old TSF DLL: after the
installer ran, `sweet_tsf_core-1.6.1.dll` still had the pre-install timestamp.
Check the installed file hash or timestamp before trusting a negative result.

**Status.** Implemented in the working tree and validated in the Windows 11 VM
on 2026-12-07. Chrome's normal field converted `konnnitiha`, and its password
field showed ten dots with no composition or candidate window. The test used a
new core file name (`sweet_tsf_core-test.dll`) because a same-version installer
cannot replace a loaded core with the same file name; the release version bump
provides the new name. Firefox was not retested in this run; the new path only
adds compartment checks, and the harness still covers password scopes.

### 2. IPC hard timeout and broker liveness

**Symptom.** A client that connects and stalls can hold the broker forever. A
stalled core can freeze the TSF key path.

**Cause.** The broker loop is single-threaded:

```text
accept() -> receive() -> core.request() -> respond()
```

`read_exact_timeout` only checks `CALL_TIMEOUT` when a read returns
`WouldBlock`; blocking pipe handles never do. The broker cannot accept another
connection while one client or one core call is stuck.

**Fix direction.**

- Short term: accept on the main thread and handle each connection on a worker
  with a hard deadline. Cancel with `CancelSynchronousIo` or close the handle.
- Proper fix: overlapped named-pipe I/O with `OVERLAPPED`,
  `WaitForSingleObject`, and `CancelIoEx`.
- Client: never block the TSF UI thread on a core call. Use a worker plus a
  cache, return an empty result on timeout, and reconnect or restart the broker.
- Add a watchdog that terminates and restarts a broker or core that misses its
  deadline.

**Acceptance.**

- A stalled client cannot delay another conversion by more than the timeout.
- The broker keeps accepting connections while one client is stalled.
- The TSF remains responsive when the core is slow, stopped, or killed.
- A timed-out core is restarted on the next request.

**Threat note.** The WAI pipe DACL grants `ALL APPLICATION PACKAGES`, so any
AppContainer that knows the per-user token can connect and stall the broker.
This is a local denial-of-service issue, not only an accidental-hang issue.

### 3. AppContainer trust boundary

**Symptom.** An AppContainer client cannot open the medium-IL broker process for
the image check. `RemoteConverter::connect` falls back to
`Client::connect_app_container`, which skips the image check. The fallback
currently runs on any connect error, including an image mismatch.

**Risk.**

- A same-user process that creates the pipe before the broker can impersonate
  it. A low-IL squatter is visible to the AppContainer client and should be
  rejected; a medium-IL squatter is not visible and remains a residual risk.
- The pipe DACL grants every AppContainer, and the broker does not authenticate
  the client. A malicious UWP app can send `Shutdown`, `Learn`, or
  `ApplyOptions`, or simply exhaust the broker.

**Fix direction.**

- Return a typed error from `check_server_image` and fall back only when the
  image cannot be inspected (for example, `OpenProcess` returns access denied).
  Do not fall back when the image path was read and does not match.
- Identify AppContainer clients in the broker with
  `GetNamedPipeClientProcessId` + `TokenIsAppContainer`. Reject sensitive
  requests (`Shutdown`, `Learn`, `ApplyOptions`) from AppContainer clients, or
  require explicit user consent for learning.
- Start the broker at sign-in to reduce the squatting window.
- Consider a random per-install token stored in a location readable by the user
  and AppContainers. This reduces blind squatting but does not stop a targeted
  same-user attacker.
- Longer term, use a SYSTEM service or another attested component if full
  desktop-parity server verification is required.

**Acceptance.**

- A low-IL process that squats the pipe cannot impersonate the broker.
- A malicious AppContainer cannot stop the core or poison learning.
- The residual risk for a medium-IL same-user squatter is documented.

**Decision point.** If UWP support is not required for a build, remove the
`ALL APPLICATION PACKAGES` grant instead of carrying this boundary.

### 4. Multi-user uninstall and file replacement

**Symptom.** The uninstaller stops only the core of the user running it. Another
signed-in user keeps a broker and core running, with DLLs and the dictionary
mapped, until that user signs out.

**Fix direction.**

- Enumerate active sessions with `WTSEnumerateSessions`, obtain each user token
  with `WTSQueryUserToken`, and run `sweet-core-server.exe --shutdown` as that
  user with `CreateProcessAsUser`.
- Or schedule deletion with `MoveFileEx(..., DELAY_UNTIL_REBOOT)` and tell the
  user that a restart is required.
- Or register a per-user sign-out task that stops the core.

**Acceptance.**

- Install, update, and uninstall succeed with more than one user signed in.
- No orphaned broker or core remains after uninstall.
- No file-in-use error when replacing the TSF DLLs or the dictionary.
- The graceful shutdown path runs so pending history writes are flushed.

## P1: quality work

### 5. Cancellation for live conversion

**Symptom.** `ConverterApi::convert_best_while` can stop early in-process, but
`RemoteConverter` ignores the `still_needed` callback. A stale live conversion
runs to completion on the core, and the broker serializes it behind newer work.

**Fix direction.**

- Add request IDs and a `Cancel` request, and have the core check an atomic flag
  between conversion steps.
- Or coalesce requests in the TSF and keep only the newest generation.
- Or run conversion on a worker and discard stale results, accepting the wasted
  core work.

**Acceptance.** A stale live conversion does not delay the latest result beyond
the agreed latency budget, and core CPU use stays bounded while typing fast.

### 6. Persistent connection / multiplexing

**Symptom.** Every call opens a pipe connection, writes one frame, reads one
frame, and closes it. This is simple but adds connect and JSON overhead to every
keystroke.

**Fix direction.**

- Use a persistent connection with request IDs, or a small connection pool.
- Handle reconnect, core version changes, timeouts, and head-of-line blocking.
- Measure first. If p95 conversion latency is already acceptable, keep the
  one-shot design and document the choice.

**Acceptance.** A measured latency improvement, with no regression in timeout,
restart, or version-upgrade behavior.

## P2: roadmap

### 7. Remote core on fcitx5 / IBus, macOS, and Android

`core-ipc` already has a Unix socket transport and peer-UID checks. The Windows
AppContainer model does not port directly.

- fcitx5 / IBus: connect the addon to a separate `sweet-core-server` process;
  choose a Linux isolation model (systemd unit, bubblewrap, seccomp).
- macOS: XPC / Mach service or Unix socket, plus InputMethodKit and sandbox
  entitlements.
- Android: Binder / service if a separate parser process is worth the cost. The
  IME app is already sandboxed, so this is lower priority.

Each platform needs its own threat model. This is not a Windows v2 blocker.

### 8. MSIX appSilo for the settings app

The TSF is an in-process COM DLL loaded into other applications. It cannot be
packaged as an appSilo app. The meaningful boundary is the parser core, which
the WAI build already isolates in an AppContainer.

Packaging the settings app as appSilo is possible but optional. It does not
improve the IME's password or dictionary isolation.

## Accepted limitations

- The TSF itself cannot run in an appSilo package; it must load in the host
  application.
- Full desktop-parity server verification for AppContainer clients needs a
  privileged or attested component. The prototype accepts a weaker boundary and
  documents it.
- WAI / remote mode is Windows-only for v2.
- The settings UI does not manage trusted-input sidecars yet.
- Authenticode signing (M-1) is still required for distribution and Windows app
  testing on other machines.

## Release milestone: v2.0.0-wai-prototype.1

Cut this pre-release after all P0 items are complete. P1 and P2 can remain
documented limitations.

`2.0.0-wai-prototype.1` is valid SemVer. The settings updater's
`compare_versions` orders it after `2.0.0-alpha.*` and before `2.0.0`.
`Channel::of` classifies it as Beta because the pre-release does not start with
`alpha`. The WAI asset is `SweetIME-Setup-WAI.exe`, not the updater's
`SweetIME-Setup.exe`, so `release_from` will not attach it as an automatic
update. Decide whether that is desired before publishing; use a draft release
or a dedicated channel if the prototype should not appear in the Beta or Alpha
lists at all.

- Bump the workspace version in `Cargo.toml`, the Sweet IME entries in
  `Cargo.lock`, and `nix/package.nix` to `2.0.0-wai-prototype.1`.
- Rebuild both installers. `scripts/build.ps1` names the TSF core
  `sweet_tsf_core-2.0.0-wai-prototype.1.dll` and writes that name to
  `core.txt`; confirm both the x64 and x86 values.
- Update `docs/V2-PROTOTYPE.md` and this memo with the final status.
- Run the validation checklist below on a clean VM.
- Tag `v2.0.0-wai-prototype.1` and publish it as a pre-release. The build is
  unsigned; keep the Authenticode M-1 note in the release text.

## Validation checklist

- `cargo test --locked --workspace --all-targets -- --test-threads=1`
- `cargo build --locked --release -p sweet-tsf` for x64 and
  `i686-pc-windows-msvc`.
- Build both installers and run `--verify`.
- Clean VM install, then confirm the installed TSF DLL timestamp or hash.
- Chrome normal field, Chrome password field, Firefox password field.
- UWP Settings search field.
- Lock screen, sign-in, and UAC.
- Two-user install, update, and uninstall.
- IPC stress: stalled client, slow core, killed broker, timed-out request.

## Validation log

### 2026-12-07: Chrome / Electron password fields

- The WAI test build was installed in the Windows 11 VM.
- Chrome normal field: `konnnitiha` produced a composition and candidates.
- Chrome password field: ten dots, no composition, no candidate window.
- The first attempt still loaded the old core because `core.txt` named the old
  `sweet_tsf_core-1.6.1.dll`. A test core with a new file name
  (`sweet_tsf_core-test.dll`) was installed beside it and selected through
  `core.txt`; that is the path the version bump will use in the release.
- `cargo test --locked --workspace --all-targets -- --test-threads=1` passes
  after the `sweet-core-ipc` round-trip test uses a test-only pipe token. The
  production token collides with a live installed core on a developer machine.

## References

- `crates/core-ipc/src/lib.rs`: pipe DACL, frame limits, `CALL_TIMEOUT`,
  `check_server_image`, `connect_app_container`.
- `crates/core-broker/src/main.rs`: broker loop, AppContainer spawn, job object.
- `crates/core-client/src/lib.rs`: fallback, version restart, spawn policy.
- `crates/tsf/src/service.rs`: key gate, focus tracking, compartment sinks.
- `crates/installer/src/ops.rs`: Run key, `stop_core`, AppContainer ACL.
- `crates/installer/src/workflow.rs`: update and uninstall flow.
- `docs/V2-PROTOTYPE.md`: architecture and current behavior.
