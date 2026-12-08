//! OS-level sandboxing for the out-of-process conversion core (`sweet-core-server`).
//!
//! - **Linux**: `PR_SET_NO_NEW_PRIVS` + `PR_SET_DUMPABLE(0)` + Landlock LSM
//!   (kernel >= 5.13, filesystem & ABI v4 TCP restriction) + seccomp-BPF
//!   (blocks non-`AF_UNIX` sockets, `execve`/`execveat`, `ptrace`, mount/namespace,
//!   `io_uring`, `bpf`, module loading, and cross-process memory syscalls).
//! - **macOS**: Deny-default Seatbelt profile (`sandbox_init`) allowing only
//!   Sweet IME's dictionary/config/data/cache paths and local Unix sockets while
//!   denying IP networking, `process-exec`, and unrelated filesystem access.
//! - **Windows**: No-op here; `sweet-core-broker` launches `sweet-core-server`
//!   inside an AppContainer when running in WAI mode.

#[cfg(any(target_os = "macos", test))]
use std::path::Path;
use std::path::PathBuf;

/// Paths the sandboxed core is permitted to access after startup.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
#[derive(Clone, Debug, Default)]
pub struct SandboxPaths {
    /// Directories or files the core may read (dictionaries, models, config).
    pub read_only: Vec<PathBuf>,
    /// Directories or files the core may read and write (user history, lock,
    /// endpoint file, zenz cache, log).
    pub read_write: Vec<PathBuf>,
    /// Optional filesystem path of the bound Unix domain socket (macOS `/tmp`).
    pub unix_socket: Option<PathBuf>,
}

/// Summary of the OS sandbox layers active in this process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SandboxStatus {
    pub no_new_privs: bool,
    pub dumpable_cleared: bool,
    pub landlock_abi: Option<i32>,
    pub seccomp: bool,
    pub seatbelt: bool,
    pub notes: Vec<String>,
}

impl SandboxStatus {
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.no_new_privs {
            parts.push("no_new_privs=1".to_string());
        }
        if self.dumpable_cleared {
            parts.push("dumpable=0".to_string());
        }
        if let Some(abi) = self.landlock_abi {
            parts.push(format!("landlock=v{abi}"));
        }
        if self.seccomp {
            parts.push("seccomp=1".to_string());
        }
        if self.seatbelt {
            parts.push("seatbelt=1".to_string());
        }
        if parts.is_empty() {
            parts.push("none".to_string());
        }
        if !self.notes.is_empty() {
            parts.push(format!("notes=[{}]", self.notes.join("; ")));
        }
        parts.join(" ")
    }
}

/// Applies all supported OS sandbox layers to the current process.
///
/// Errors are recorded in [`SandboxStatus::notes`] rather than aborting startup
/// on older kernels (e.g. Linux < 5.13 without Landlock), while still applying
/// every other layer that succeeds.
pub fn apply(paths: &SandboxPaths) -> SandboxStatus {
    #[cfg(target_os = "linux")]
    {
        linux::apply(paths)
    }
    #[cfg(target_os = "macos")]
    {
        macos::apply(paths)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = paths;
        SandboxStatus::default()
    }
}

/// Escapes a path string for a macOS Seatbelt SBPL double-quoted literal.
/// Rejects strings containing NUL or ASCII control characters.
#[cfg(any(target_os = "macos", test))]
fn sbpl_escape(text: &str) -> Option<String> {
    if text.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    Some(out)
}

#[cfg(any(target_os = "macos", test))]
fn add_resolved_variants(path: &Path, out: &mut Vec<PathBuf>) {
    if !out.iter().any(|p| p == path) {
        out.push(path.to_path_buf());
    }
    if let Ok(canon) = std::fs::canonicalize(path)
        && !out.iter().any(|p| p == &canon)
    {
        out.push(canon);
    }
}

/// Builds a deny-default Seatbelt SBPL profile for `sweet-core-server`.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn build_macos_profile(paths: &SandboxPaths) -> String {
    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow signal (target self))\n\
         (allow sysctl-read)\n\
         (allow process-info-pidinfo (target self))\n\
         (allow file-read-metadata)\n\
         (allow file-read*\n\
           (literal \"/dev/null\")\n\
           (literal \"/dev/random\")\n\
           (literal \"/dev/urandom\")\n\
           (subpath \"/usr/lib\")\n\
           (subpath \"/usr/share\")\n\
           (subpath \"/System/Library\")\n\
           (subpath \"/Library/Preferences/Logging\")\n\
           (subpath \"/private/var/db/timezone\"))\n\
         (allow file-write* (literal \"/dev/null\"))\n\
         (allow network-inbound (local unix-socket))\n\
         (allow network-outbound (local unix-socket))\n\
         (allow network-bind (local unix-socket))\n",
    );

    let mut ro = Vec::new();
    for p in &paths.read_only {
        add_resolved_variants(p, &mut ro);
    }
    let mut rw = Vec::new();
    for p in &paths.read_write {
        add_resolved_variants(p, &mut rw);
    }
    let mut sock = Vec::new();
    if let Some(s) = &paths.unix_socket {
        add_resolved_variants(s, &mut sock);
        // On macOS `/tmp` resolves to `/private/tmp`; allow the resolved socket
        // literal even if the file is unlinked and recreated.
        if let Some(rest) = s.to_str().and_then(|t| t.strip_prefix("/tmp/")) {
            let private = PathBuf::from(format!("/private/tmp/{rest}"));
            if !sock.iter().any(|p| p == &private) {
                sock.push(private);
            }
        }
    }

    for p in &ro {
        if let Some(text) = p.to_str().and_then(sbpl_escape) {
            if p.is_file() {
                profile.push_str(&format!("(allow file-read* (literal \"{text}\"))\n"));
            } else {
                profile.push_str(&format!("(allow file-read* (subpath \"{text}\"))\n"));
            }
        }
    }
    for p in &rw {
        if let Some(text) = p.to_str().and_then(sbpl_escape) {
            if p.is_file() {
                profile.push_str(&format!(
                    "(allow file-read* file-write* (literal \"{text}\"))\n"
                ));
            } else {
                profile.push_str(&format!(
                    "(allow file-read* file-write* (subpath \"{text}\"))\n"
                ));
            }
        }
    }
    for s in &sock {
        if let Some(text) = s.to_str().and_then(sbpl_escape) {
            profile.push_str(&format!(
                "(allow file-read* file-write* (literal \"{text}\"))\n"
            ));
        }
    }
    profile
}

/// Classic BPF instruction (`struct sock_filter`).
#[cfg(any(target_os = "linux", test))]
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SockFilter {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

#[cfg(any(target_os = "linux", test))]
pub(crate) mod seccomp_bpf {
    use super::SockFilter;

    pub const BPF_LD: u16 = 0x00;
    pub const BPF_JMP: u16 = 0x05;
    pub const BPF_RET: u16 = 0x06;
    pub const BPF_W: u16 = 0x00;
    pub const BPF_ABS: u16 = 0x20;
    pub const BPF_JEQ: u16 = 0x10;
    pub const BPF_K: u16 = 0x00;

    pub const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
    pub const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    pub const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

    pub const OFFSET_NR: u32 = 0;
    pub const OFFSET_ARCH: u32 = 4;
    pub const OFFSET_ARG0_LO: u32 = 16;

    pub const EPERM: u32 = 1;
    pub const AF_UNIX: u32 = 1;

    #[allow(dead_code)]
    pub const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
    #[allow(dead_code)]
    pub const AUDIT_ARCH_AARCH64: u32 = 0xC000_00B7;

    /// Builds a seccomp-BPF filter that:
    /// 1. Kills the process on architecture mismatch (blocks compat ABI bypass).
    /// 2. Returns `EPERM` for every syscall in `denied_syscalls`.
    /// 3. For `socket_nr`, allows only `AF_UNIX` and returns `EPERM` for all
    ///    other address families (`AF_INET`, `AF_INET6`, `AF_NETLINK`, ...).
    /// 4. Allows all other syscalls.
    pub fn build(audit_arch: u32, socket_nr: u32, denied_syscalls: &[u32]) -> Vec<SockFilter> {
        let mut prog = Vec::with_capacity(denied_syscalls.len() + 10);
        // 0: load seccomp_data.arch
        prog.push(SockFilter {
            code: BPF_LD | BPF_W | BPF_ABS,
            jt: 0,
            jf: 0,
            k: OFFSET_ARCH,
        });
        // 1: if arch == audit_arch jump over kill (jt = 1)
        prog.push(SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 1,
            jf: 0,
            k: audit_arch,
        });
        // 2: kill on wrong architecture
        prog.push(SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_KILL_PROCESS,
        });
        // 3: load seccomp_data.nr
        prog.push(SockFilter {
            code: BPF_LD | BPF_W | BPF_ABS,
            jt: 0,
            jf: 0,
            k: OFFSET_NR,
        });

        // Indices of the trailing blocks:
        //   4 .. 4 + D        : denied_syscalls JEQ checks
        //   4 + D             : socket_nr JEQ check
        //   4 + D + 1         : load arg0 (domain)
        //   4 + D + 2         : AF_UNIX JEQ check
        //   4 + D + 3         : RET ERRNO(EPERM)  <-- deny_idx
        //   4 + D + 4         : RET ALLOW         <-- allow_idx
        let d = denied_syscalls.len();
        let deny_idx = 4 + d + 3;
        let allow_idx = 4 + d + 4;

        for (i, &nr) in denied_syscalls.iter().enumerate() {
            let cur = 4 + i;
            let jump_to_deny = u8::try_from(deny_idx - (cur + 1)).expect("seccomp filter too long");
            prog.push(SockFilter {
                code: BPF_JMP | BPF_JEQ | BPF_K,
                jt: jump_to_deny,
                jf: 0,
                k: nr,
            });
        }

        // If nr == socket_nr, inspect arg0; otherwise jump straight to allow.
        let sock_cur = 4 + d;
        let jump_to_allow_from_sock =
            u8::try_from(allow_idx - (sock_cur + 1)).expect("seccomp jump");
        prog.push(SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 0,
            jf: jump_to_allow_from_sock,
            k: socket_nr,
        });
        // Load socket domain (`args[0]`).
        prog.push(SockFilter {
            code: BPF_LD | BPF_W | BPF_ABS,
            jt: 0,
            jf: 0,
            k: OFFSET_ARG0_LO,
        });
        // Allow only AF_UNIX; fall through to deny_idx otherwise.
        prog.push(SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 1,
            jf: 0,
            k: AF_UNIX,
        });
        // deny_idx: EPERM
        prog.push(SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ERRNO | EPERM,
        });
        // allow_idx: ALLOW
        prog.push(SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ALLOW,
        });
        debug_assert_eq!(prog.len(), allow_idx + 1);
        prog
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use super::{SandboxPaths, SandboxStatus, SockFilter, seccomp_bpf};

    // Landlock syscall numbers are identical on x86_64 and aarch64.
    const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
    const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
    const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

    const ACCESS_FS_EXECUTE: u64 = 1 << 0;
    const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
    const ACCESS_FS_READ_FILE: u64 = 1 << 2;
    const ACCESS_FS_READ_DIR: u64 = 1 << 3;
    const ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
    const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
    const ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
    const ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
    const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
    const ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
    const ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
    const ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
    const ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
    const ACCESS_FS_REFER: u64 = 1 << 13; // ABI >= 2
    const ACCESS_FS_TRUNCATE: u64 = 1 << 14; // ABI >= 3

    const ACCESS_NET_BIND_TCP: u64 = 1 << 0; // ABI >= 4
    const ACCESS_NET_CONNECT_TCP: u64 = 1 << 1; // ABI >= 4

    const ACCESS_FS_ALL_V1: u64 = ACCESS_FS_EXECUTE
        | ACCESS_FS_WRITE_FILE
        | ACCESS_FS_READ_FILE
        | ACCESS_FS_READ_DIR
        | ACCESS_FS_REMOVE_DIR
        | ACCESS_FS_REMOVE_FILE
        | ACCESS_FS_MAKE_CHAR
        | ACCESS_FS_MAKE_DIR
        | ACCESS_FS_MAKE_REG
        | ACCESS_FS_MAKE_SOCK
        | ACCESS_FS_MAKE_FIFO
        | ACCESS_FS_MAKE_BLOCK
        | ACCESS_FS_MAKE_SYM;

    #[repr(C)]
    struct LandlockRulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
    }

    #[repr(C, packed)]
    struct LandlockPathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    pub fn apply(paths: &SandboxPaths) -> SandboxStatus {
        let mut status = SandboxStatus::default();

        // 1. Disallow core dumps and same-user ptrace attachment.
        if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } == 0 {
            status.dumpable_cleared = true;
        } else {
            status.notes.push(format!(
                "PR_SET_DUMPABLE failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        // 2. Required for unprivileged Landlock and seccomp filters.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } == 0 {
            status.no_new_privs = true;
        } else {
            status.notes.push(format!(
                "PR_SET_NO_NEW_PRIVS failed: {}",
                std::io::Error::last_os_error()
            ));
            return status;
        }

        // 3. Landlock LSM filesystem (and ABI >= 4 TCP) restriction.
        match apply_landlock(paths) {
            Ok(abi) => status.landlock_abi = Some(abi),
            Err(note) => status.notes.push(note),
        }

        // 4. seccomp-BPF syscall filter.
        match apply_seccomp() {
            Ok(()) => status.seccomp = true,
            Err(note) => status.notes.push(note),
        }

        status
    }

    fn apply_landlock(paths: &SandboxPaths) -> Result<i32, String> {
        let abi = unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                std::ptr::null::<LandlockRulesetAttr>(),
                0usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        if abi < 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!("landlock unavailable: {err}"));
        }
        let abi = abi as i32;

        let mut handled_fs = ACCESS_FS_ALL_V1;
        if abi >= 2 {
            handled_fs |= ACCESS_FS_REFER;
        }
        if abi >= 3 {
            handled_fs |= ACCESS_FS_TRUNCATE;
        }
        let (handled_net, attr_size) = if abi >= 4 {
            (
                ACCESS_NET_BIND_TCP | ACCESS_NET_CONNECT_TCP,
                std::mem::size_of::<LandlockRulesetAttr>(),
            )
        } else {
            (0, std::mem::size_of::<u64>())
        };

        let attr = LandlockRulesetAttr {
            handled_access_fs: handled_fs,
            handled_access_net: handled_net,
        };
        let ruleset_fd = unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                &attr as *const LandlockRulesetAttr,
                attr_size,
                0u32,
            )
        };
        if ruleset_fd < 0 {
            return Err(format!(
                "landlock_create_ruleset failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let ruleset_fd = ruleset_fd as i32;

        let ro_dir = (ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR) & handled_fs;
        let ro_file = ACCESS_FS_READ_FILE & handled_fs;
        let rw_dir = (ACCESS_FS_READ_FILE
            | ACCESS_FS_WRITE_FILE
            | ACCESS_FS_READ_DIR
            | ACCESS_FS_REMOVE_FILE
            | ACCESS_FS_REMOVE_DIR
            | ACCESS_FS_MAKE_REG
            | ACCESS_FS_MAKE_DIR
            | ACCESS_FS_REFER
            | ACCESS_FS_TRUNCATE)
            & handled_fs;
        let rw_file =
            (ACCESS_FS_READ_FILE | ACCESS_FS_WRITE_FILE | ACCESS_FS_TRUNCATE) & handled_fs;

        // Allow system CPU/memory info for Rayon thread count and system_load.
        for sys_path in [
            Path::new("/proc/stat"),
            Path::new("/proc/meminfo"),
            Path::new("/sys/devices/system/cpu"),
            Path::new("/dev/urandom"),
            Path::new("/dev/null"),
        ] {
            add_path_rule(ruleset_fd, sys_path, ro_dir, ro_file);
        }

        for p in &paths.read_only {
            add_path_rule(ruleset_fd, p, ro_dir, ro_file);
        }
        for p in &paths.read_write {
            add_path_rule(ruleset_fd, p, rw_dir, rw_file);
        }
        if let Some(sock) = &paths.unix_socket {
            add_path_rule(ruleset_fd, sock, rw_dir, rw_file);
        }

        let res = unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd, 0u32) };
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(ruleset_fd) };
        if res < 0 {
            return Err(format!("landlock_restrict_self failed: {err}"));
        }
        Ok(abi)
    }

    fn add_path_rule(ruleset_fd: i32, path: &Path, dir_access: u64, file_access: u64) {
        let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
            return;
        };
        let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd < 0 {
            return;
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let is_dir = unsafe { libc::fstat(fd, &mut st) } == 0
            && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
        let allowed_access = if is_dir { dir_access } else { file_access };
        if allowed_access != 0 {
            let rule = LandlockPathBeneathAttr {
                allowed_access,
                parent_fd: fd,
            };
            unsafe {
                let _ = libc::syscall(
                    SYS_LANDLOCK_ADD_RULE,
                    ruleset_fd,
                    LANDLOCK_RULE_PATH_BENEATH,
                    &rule as *const LandlockPathBeneathAttr,
                    0u32,
                );
            }
        }
        unsafe { libc::close(fd) };
    }

    fn apply_seccomp() -> Result<(), String> {
        #[cfg(target_arch = "x86_64")]
        let (arch, socket_nr, denied): (u32, u32, &[u32]) = (
            seccomp_bpf::AUDIT_ARCH_X86_64,
            41, // socket
            &[
                59,  // execve
                322, // execveat
                101, // ptrace
                165, // mount
                272, // unshare
                308, // setns
                321, // bpf
                425, // io_uring_setup
                323, // userfaultfd
                246, // kexec_load
                320, // kexec_file_load
                175, // init_module
                313, // finit_module
                310, // process_vm_readv
                311, // process_vm_writev
            ],
        );
        #[cfg(target_arch = "aarch64")]
        let (arch, socket_nr, denied): (u32, u32, &[u32]) = (
            seccomp_bpf::AUDIT_ARCH_AARCH64,
            198, // socket
            &[
                221, // execve
                281, // execveat
                117, // ptrace
                40,  // mount
                97,  // unshare
                268, // setns
                280, // bpf
                425, // io_uring_setup
                282, // userfaultfd
                104, // kexec_load
                294, // kexec_file_load
                105, // init_module
                273, // finit_module
                270, // process_vm_readv
                271, // process_vm_writev
            ],
        );
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            return Err("seccomp unsupported on this Linux architecture".into());
        }

        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            let filter = seccomp_bpf::build(arch, socket_nr, denied);
            let prog = SockFprog {
                len: u16::try_from(filter.len()).map_err(|_| "seccomp filter overflow")?,
                filter: filter.as_ptr(),
            };
            let res = unsafe {
                libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER,
                    &prog as *const SockFprog,
                )
            };
            if res < 0 {
                return Err(format!(
                    "PR_SET_SECCOMP failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{CStr, CString};

    use super::{SandboxPaths, SandboxStatus, build_macos_profile};

    unsafe extern "C" {
        fn sandbox_init(
            profile: *const libc::c_char,
            flags: u64,
            errorbuf: *mut *mut libc::c_char,
        ) -> libc::c_int;
        fn sandbox_free_error(errorbuf: *mut libc::c_char);
    }

    pub fn apply(paths: &SandboxPaths) -> SandboxStatus {
        let mut status = SandboxStatus::default();
        let profile = build_macos_profile(paths);
        let Ok(cprofile) = CString::new(profile) else {
            status
                .notes
                .push("seatbelt profile contained interior NUL".into());
            return status;
        };
        let mut errorbuf: *mut libc::c_char = std::ptr::null_mut();
        let rc = unsafe { sandbox_init(cprofile.as_ptr(), 0, &mut errorbuf) };
        if rc == 0 {
            status.seatbelt = true;
        } else {
            let msg = if errorbuf.is_null() {
                format!("sandbox_init returned {rc}")
            } else {
                let text = unsafe { CStr::from_ptr(errorbuf) }
                    .to_string_lossy()
                    .into_owned();
                unsafe { sandbox_free_error(errorbuf) };
                format!("sandbox_init failed: {text}")
            };
            status.notes.push(msg);
        }
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sbpl_escape_handles_quotes_and_rejects_control_chars() {
        assert_eq!(
            sbpl_escape(r#"/tmp/a "b"\c"#).as_deref(),
            Some(r#"/tmp/a \"b\"\\c"#)
        );
        assert!(sbpl_escape("/tmp/bad\npath").is_none());
        assert!(sbpl_escape("/tmp/bad\0path").is_none());
    }

    #[test]
    fn macos_profile_denies_by_default_and_includes_only_declared_paths() {
        let paths = SandboxPaths {
            read_only: vec![PathBuf::from("/opt/sweet/share")],
            read_write: vec![PathBuf::from(
                "/Users/test/Library/Application Support/SweetIME",
            )],
            unix_socket: Some(PathBuf::from("/tmp/sweet-ime-core-abc")),
        };
        let profile = build_macos_profile(&paths);
        assert!(profile.starts_with("(version 1)\n(deny default)\n"));
        assert!(profile.contains("(subpath \"/opt/sweet/share\")"));
        assert!(profile.contains("(subpath \"/Users/test/Library/Application Support/SweetIME\")"));
        assert!(profile.contains("(literal \"/tmp/sweet-ime-core-abc\")"));
        assert!(profile.contains("(literal \"/private/tmp/sweet-ime-core-abc\")"));
        assert!(!profile.contains("process-exec"));
        assert!(!profile.contains("network-outbound (remote"));
    }

    #[test]
    fn seccomp_bpf_program_has_valid_jump_targets() {
        for (arch, sock_nr) in [
            (seccomp_bpf::AUDIT_ARCH_X86_64, 41),
            (seccomp_bpf::AUDIT_ARCH_AARCH64, 198),
        ] {
            let prog = seccomp_bpf::build(arch, sock_nr, &[59, 101, 322]);
            let deny_idx = prog.len() - 2;
            let allow_idx = prog.len() - 1;
            assert_eq!(prog[1].k, arch);
            assert_eq!(
                prog[deny_idx].k,
                seccomp_bpf::SECCOMP_RET_ERRNO | seccomp_bpf::EPERM
            );
            assert_eq!(prog[allow_idx].k, seccomp_bpf::SECCOMP_RET_ALLOW);
            // Verify every denied-syscall JEQ jumps directly to deny_idx.
            for i in 4..7 {
                assert_eq!(i + 1 + prog[i].jt as usize, deny_idx);
            }
        }
    }

    /// Runs a real OS sandbox check in a child process so the test runner itself
    /// is never restricted.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn sandbox_blocks_network_exec_and_outside_reads() {
        let base =
            std::env::temp_dir().join(format!("sweet-core-sandbox-test-{}", std::process::id()));
        let allowed = base.join("allowed");
        let secret_dir = base.join("secret");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&secret_dir).unwrap();
        let secret_file = secret_dir.join("key.txt");
        std::fs::write(&secret_file, "top-secret").unwrap();

        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            let status = apply(&SandboxPaths {
                read_only: vec![],
                read_write: vec![allowed.clone()],
                unix_socket: None,
            });
            // 1. Allowed directory must remain readable and writable.
            let ok_file = allowed.join("probe.txt");
            if std::fs::write(&ok_file, "hello").is_err()
                || std::fs::read_to_string(&ok_file).as_deref() != Ok("hello")
            {
                unsafe { libc::_exit(10) };
            }
            // 2. TCP networking must be denied (seccomp on Linux, Seatbelt on macOS).
            if (status.seccomp || status.seatbelt)
                && std::net::TcpListener::bind("127.0.0.1:0").is_ok()
            {
                unsafe { libc::_exit(11) };
            }
            // 3. Process exec must be denied.
            if (status.seccomp || status.seatbelt)
                && std::process::Command::new("/bin/true").status().is_ok()
            {
                unsafe { libc::_exit(12) };
            }
            // 4. Outside filesystem reads must be denied when Landlock or Seatbelt is active.
            if (status.landlock_abi.is_some() || status.seatbelt)
                && std::fs::read_to_string(&secret_file).is_ok()
            {
                unsafe { libc::_exit(13) };
            }
            unsafe { libc::_exit(0) };
        }

        let mut wstatus: libc::c_int = 0;
        let waited = unsafe { libc::waitpid(pid, &mut wstatus, 0) };
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(waited, pid);
        assert!(
            libc::WIFEXITED(wstatus) && libc::WEXITSTATUS(wstatus) == 0,
            "sandbox child failed with status {wstatus} (exit code {})",
            libc::WEXITSTATUS(wstatus)
        );
    }
}
