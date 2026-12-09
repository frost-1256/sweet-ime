//! Unified OS-level sandboxing for the v2.0.0 out-of-process conversion core.
//!
//! All three desktop sandbox backends live here behind a shared [`SandboxPaths`]
//! policy and [`SandboxStatus`] reporter:
//!
//! - **Windows (AppContainer + Win32 process mitigations)**: [`windows_app_container`]
//!   creates or derives the `SweetIME.Core` AppContainer profile, applies
//!   least-privilege read-only / read-write ACLs from [`SandboxPaths`], spawns
//!   `sweet-core-server.exe --stdio` inside the AppContainer with Win32
//!   process mitigation policies (Win32k syscall disable, ACG dynamic-code
//!   prohibition, child-process restriction, strict handles, no remote/low-IL
//!   image loads) attached to a kill-on-close Job object, and exposes
//!   token-inspection helpers ([`is_current_process_app_container`],
//!   [`is_process_app_container`], [`is_current_process_elevated`]).
//! - **Linux (`x86_64` / `aarch64`)**: [`apply`] sets `RLIMIT_CORE = 0`,
//!   `PR_SET_DUMPABLE(0)`, and `PR_SET_NO_NEW_PRIVS`, restricts filesystem
//!   (and ABI v4+ TCP) access with Landlock LSM, and installs a thread-synced
//!   (`SECCOMP_FILTER_FLAG_TSYNC`) seccomp-BPF filter blocking `execve`/
//!   `execveat`, `fork`/`vfork`, `ptrace`, mount/namespace, `bpf`, `io_uring`,
//!   `userfaultfd`, module/kexec loading, cross-process memory syscalls, and
//!   all sockets in `--stdio` mode (or all non-`AF_UNIX` sockets in `--serve`
//!   mode).
//! - **macOS (`arm64` / `x86_64`)**: [`apply`] sets `RLIMIT_CORE = 0` and
//!   installs a deny-default Seatbelt SBPL profile via `sandbox_init`,
//!   permitting only the declared Sweet IME paths, minimal system runtime
//!   libraries, and (in `--serve` mode only) local Unix domain sockets.

#[cfg(any(target_os = "macos", test))]
use std::path::Path;
use std::path::PathBuf;

/// Paths the sandboxed core is permitted to access.
///
/// Used identically across all platforms: Windows AppContainer ACL grants,
/// Linux Landlock rules, and macOS Seatbelt profiles.
#[derive(Clone, Debug, Default)]
pub struct SandboxPaths {
    /// Directories or files the core may read (dictionaries, models, external
    /// dictionaries, and on Windows the core binary directory).
    pub read_only: Vec<PathBuf>,
    /// Directories or files the core may read and write (config/history,
    /// per-user data, endpoint/lock/log files, and zenz cache).
    pub read_write: Vec<PathBuf>,
    /// Optional filesystem path of the bound Unix domain socket (macOS `/tmp`).
    pub unix_socket: Option<PathBuf>,
    /// Whether the core needs to create/accept Unix domain sockets (`--serve`).
    /// When `false` (`--stdio` mode), Linux seccomp blocks `socket`/`connect`/
    /// `bind`/`listen`/`accept` unconditionally (including `AF_UNIX`) and
    /// macOS Seatbelt omits all `network-*` rules.
    pub allow_unix_socket: bool,
}

/// Summary of the OS sandbox layers active in the current process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SandboxStatus {
    pub app_container: bool,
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
        if self.app_container {
            parts.push("app_container=1".to_string());
        }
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

/// Applies all supported in-process OS sandbox layers to the current process.
///
/// - On Linux: `PR_SET_DUMPABLE(0)` + `PR_SET_NO_NEW_PRIVS` + Landlock + seccomp.
/// - On macOS: deny-default Seatbelt profile (`sandbox_init`).
/// - On Windows: AppContainer isolation is applied at process creation by
///   [`windows_app_container::spawn_app_container`]; this reports whether the
///   current process is running inside an AppContainer.
pub fn apply(paths: &SandboxPaths) -> SandboxStatus {
    #[cfg(target_os = "linux")]
    {
        linux::apply(paths)
    }
    #[cfg(target_os = "macos")]
    {
        macos::apply(paths)
    }
    #[cfg(windows)]
    {
        let _ = paths;
        SandboxStatus {
            app_container: is_current_process_app_container(),
            ..SandboxStatus::default()
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = paths;
        SandboxStatus::default()
    }
}

/// Whether the current process is running inside a Windows AppContainer.
#[cfg(windows)]
pub fn is_current_process_app_container() -> bool {
    windows_app_container::is_current_process_app_container()
}

/// Always `false` on non-Windows platforms.
#[cfg(not(windows))]
pub fn is_current_process_app_container() -> bool {
    false
}

/// Whether the current process runs with an elevated administrator token.
#[cfg(windows)]
pub fn is_current_process_elevated() -> bool {
    windows_app_container::is_current_process_elevated()
}

/// Always `false` on non-Windows platforms.
#[cfg(not(windows))]
pub fn is_current_process_elevated() -> bool {
    false
}

/// Whether `pid` belongs to a Windows AppContainer process. `None` means the
/// process could not be inspected (for example, an elevated desktop client
/// inspected from a medium-IL broker); callers must not treat `None` as an
/// AppContainer.
#[cfg(windows)]
pub fn is_process_app_container(pid: u32) -> Option<bool> {
    windows_app_container::is_process_app_container(pid)
}

/// Standalone Win32 AppContainer launcher and token helpers (not MSIX `appSilo`).
#[cfg(windows)]
pub mod windows_app_container {
    use std::ffi::{OsStr, c_void};
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};

    use widestring::U16CString;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_SUCCESS, GetLastError, HANDLE, HANDLE_FLAG_INHERIT,
        INVALID_HANDLE_VALUE, LocalFree, SetHandleInformation,
    };
    use windows_sys::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, SE_FILE_OBJECT, SetEntriesInAclW,
        SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::Isolation::{
        CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, FreeSid, GetTokenInformation, NO_INHERITANCE, PSID,
        SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES, SUB_CONTAINERS_AND_OBJECTS_INHERIT,
        TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation, TokenIsAppContainer,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, DETACHED_PROCESS, DeleteProcThreadAttributeList,
        EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, InitializeProcThreadAttributeList,
        OpenProcess, OpenProcessToken, PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY,
        PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
        PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTF_USESTDHANDLES,
        STARTUPINFOEXW, UpdateProcThreadAttribute,
    };

    use super::SandboxPaths;

    pub const APP_CONTAINER_NAME: &str = "SweetIME.Core";
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const GENERIC_EXECUTE: u32 = 0x2000_0000;
    const DELETE: u32 = 0x0001_0000;

    // WinBase.h process creation mitigation policy bitmasks for the headless
    // AppContainer conversion core.
    const PROCESS_CREATION_MITIGATION_POLICY_STRICT_HANDLE_CHECKS_ALWAYS_ON: u64 = 1u64 << 24;
    const PROCESS_CREATION_MITIGATION_POLICY_WIN32K_SYSTEM_CALL_DISABLE_ALWAYS_ON: u64 = 1u64 << 28;
    const PROCESS_CREATION_MITIGATION_POLICY_EXTENSION_POINT_DISABLE_ALWAYS_ON: u64 = 1u64 << 32;
    const PROCESS_CREATION_MITIGATION_POLICY_PROHIBIT_DYNAMIC_CODE_ALWAYS_ON: u64 = 1u64 << 36;
    const PROCESS_CREATION_MITIGATION_POLICY_FONT_DISABLE_ALWAYS_ON: u64 = 1u64 << 48;
    const PROCESS_CREATION_MITIGATION_POLICY_IMAGE_LOAD_NO_REMOTE_ALWAYS_ON: u64 = 1u64 << 52;
    const PROCESS_CREATION_MITIGATION_POLICY_IMAGE_LOAD_NO_LOW_LABEL_ALWAYS_ON: u64 = 1u64 << 56;
    const PROCESS_CREATION_CHILD_PROCESS_RESTRICTED: u32 = 0x01;

    const APP_CONTAINER_MITIGATION_POLICY: u64 =
        PROCESS_CREATION_MITIGATION_POLICY_STRICT_HANDLE_CHECKS_ALWAYS_ON
            | PROCESS_CREATION_MITIGATION_POLICY_WIN32K_SYSTEM_CALL_DISABLE_ALWAYS_ON
            | PROCESS_CREATION_MITIGATION_POLICY_EXTENSION_POINT_DISABLE_ALWAYS_ON
            | PROCESS_CREATION_MITIGATION_POLICY_PROHIBIT_DYNAMIC_CODE_ALWAYS_ON
            | PROCESS_CREATION_MITIGATION_POLICY_FONT_DISABLE_ALWAYS_ON
            | PROCESS_CREATION_MITIGATION_POLICY_IMAGE_LOAD_NO_REMOTE_ALWAYS_ON
            | PROCESS_CREATION_MITIGATION_POLICY_IMAGE_LOAD_NO_LOW_LABEL_ALWAYS_ON;

    /// Owns the Windows process and kill-on-close Job handles for a spawned
    /// AppContainer child after its stdio pipes have been split out.
    pub struct AppContainerProcess {
        pid: u32,
        process: HANDLE,
        _job: HANDLE,
    }

    impl AppContainerProcess {
        /// OS process ID of the launched AppContainer child.
        pub fn pid(&self) -> u32 {
            self.pid
        }
    }

    impl Drop for AppContainerProcess {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.process);
                let _ = CloseHandle(self._job);
            }
        }
    }

    /// A child process launched inside the `SweetIME.Core` AppContainer with
    /// redirected stdin/stdout pipes and a kill-on-close Job object.
    pub struct AppContainerChild {
        pub stdin: File,
        pub stdout: File,
        process: AppContainerProcess,
    }

    impl AppContainerChild {
        /// OS process ID of the launched AppContainer child.
        pub fn pid(&self) -> u32 {
            self.process.pid()
        }

        /// Splits the child into its `stdin`, `stdout`, and process/job guard
        /// so `stdin` can be shared (for out-of-band `Request::Cancel`) while
        /// `stdout` is read on a dedicated worker thread.
        pub fn into_parts(self) -> (File, File, AppContainerProcess) {
            (self.stdin, self.stdout, self.process)
        }

        #[cfg(test)]
        pub(crate) fn process_handle(&self) -> HANDLE {
            self.process.process
        }
    }

    /// Launches `application` with `arguments` inside the `SweetIME.Core`
    /// AppContainer, granting least-privilege ACLs for `paths.read_only`
    /// (`GENERIC_READ | GENERIC_EXECUTE`) and `paths.read_write`
    /// (`GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE | DELETE`), and
    /// enabling Win32 process mitigation policies.
    pub fn spawn_app_container<S: AsRef<OsStr>>(
        application: &Path,
        arguments: &[S],
        paths: &SandboxPaths,
    ) -> io::Result<AppContainerChild> {
        let sid = app_container_sid()?;
        let result = (|| {
            for path in &paths.read_write {
                if !is_system_path(path) {
                    if !path.is_file() {
                        std::fs::create_dir_all(path)?;
                    }
                    allow(path, sid, path.is_dir(), true)?;
                }
            }
            for path in &paths.read_only {
                if path.exists() && !is_system_path(path) {
                    allow(path, sid, path.is_dir(), false)?;
                }
            }
            let (stdin, stdout, pid, process) =
                create_app_container_process(application, arguments, sid)?;
            let job = create_job(process).map_err(|error| {
                unsafe { CloseHandle(process) };
                error
            })?;
            Ok(AppContainerChild {
                stdin,
                stdout,
                process: AppContainerProcess {
                    pid,
                    process,
                    _job: job,
                },
            })
        })();
        unsafe { FreeSid(sid) };
        result
    }

    /// Builds a NUL-terminated UTF-16 Windows command line for `CreateProcessW`
    /// using standard Microsoft C runtime (`CommandLineToArgvW`) quoting rules.
    pub fn build_windows_command_line<S: AsRef<OsStr>>(
        application: &Path,
        arguments: &[S],
    ) -> io::Result<Vec<u16>> {
        let mut wide = Vec::new();
        append_windows_arg(&mut wide, application.as_os_str(), true)?;
        for arg in arguments {
            wide.push(b' ' as u16);
            append_windows_arg(&mut wide, arg.as_ref(), false)?;
        }
        wide.push(0);
        Ok(wide)
    }

    fn append_windows_arg(out: &mut Vec<u16>, arg: &OsStr, force_quote: bool) -> io::Result<()> {
        let units: Vec<u16> = arg.encode_wide().collect();
        if units.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows command-line argument contains NUL",
            ));
        }
        let needs_quote = force_quote
            || units.is_empty()
            || units
                .iter()
                .any(|&u| u == b' ' as u16 || u == b'\t' as u16 || u == b'"' as u16);
        if !needs_quote {
            out.extend_from_slice(&units);
            return Ok(());
        }
        out.push(b'"' as u16);
        let mut backslashes = 0usize;
        for u in units {
            if u == b'\\' as u16 {
                backslashes += 1;
            } else if u == b'"' as u16 {
                for _ in 0..backslashes * 2 + 1 {
                    out.push(b'\\' as u16);
                }
                out.push(b'"' as u16);
                backslashes = 0;
            } else {
                for _ in 0..backslashes {
                    out.push(b'\\' as u16);
                }
                backslashes = 0;
                out.push(u);
            }
        }
        for _ in 0..backslashes * 2 {
            out.push(b'\\' as u16);
        }
        out.push(b'"' as u16);
        Ok(())
    }

    pub fn is_current_process_app_container() -> bool {
        let mut token = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return false;
        }
        let mut value = 0u32;
        let mut size = 0u32;
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenIsAppContainer,
                (&mut value as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
                &mut size,
            )
        };
        unsafe { CloseHandle(token) };
        ok != 0 && value != 0
    }

    pub fn is_current_process_elevated() -> bool {
        let mut token = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return false;
        }
        let mut elevation: TOKEN_ELEVATION = unsafe { std::mem::zeroed() };
        let mut size = 0u32;
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                (&mut elevation as *mut TOKEN_ELEVATION).cast(),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut size,
            )
        };
        unsafe { CloseHandle(token) };
        ok != 0 && elevation.TokenIsElevated != 0
    }

    pub fn is_process_app_container(pid: u32) -> Option<bool> {
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return None;
        }
        let mut token = null_mut();
        let opened = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) };
        unsafe {
            let _ = CloseHandle(process);
        }
        if opened == 0 {
            return None;
        }
        let mut value = 0u32;
        let mut needed = 0u32;
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenIsAppContainer,
                (&mut value as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
                &mut needed,
            )
        };
        unsafe {
            let _ = CloseHandle(token);
        }
        (ok != 0).then_some(value != 0)
    }

    /// Program Files and Windows are readable/executable by AppContainers by
    /// default; changing their DACL requires administrator rights.
    fn is_system_path(path: &Path) -> bool {
        let path = path.to_string_lossy().to_ascii_lowercase();
        [
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
            "windir",
        ]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .any(|root| {
            let root = root.to_ascii_lowercase();
            !root.is_empty() && path.starts_with(&format!("{root}\\"))
        })
    }

    fn app_container_sid() -> io::Result<PSID> {
        let name = U16CString::from_str(APP_CONTAINER_NAME)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let mut sid: PSID = null_mut();
        let display = U16CString::from_str("Sweet IME core")
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let description = U16CString::from_str("Sweet IME isolated conversion core")
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let created = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                display.as_ptr(),
                description.as_ptr(),
                null(),
                0,
                &mut sid,
            )
        };
        if created as u32 == 0x8007_00b7 {
            let derived =
                unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid) };
            if derived >= 0 {
                return Ok(sid);
            }
        }
        if created < 0 {
            Err(io::Error::other(format!(
                "CreateAppContainerProfile failed: 0x{:08x}",
                created as u32
            )))
        } else {
            Ok(sid)
        }
    }

    fn allow(path: &Path, sid: PSID, directory: bool, writable: bool) -> io::Result<()> {
        let wide = U16CString::from_os_str(path.as_os_str())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let mut old_dacl = null_mut();
        let mut descriptor: *mut c_void = null_mut();
        let status = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut old_dacl,
                null_mut(),
                &mut descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let mut access: EXPLICIT_ACCESS_W = unsafe { std::mem::zeroed() };
        access.grfAccessPermissions = if writable {
            GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE | DELETE
        } else {
            GENERIC_READ | GENERIC_EXECUTE
        };
        access.grfAccessMode = GRANT_ACCESS;
        access.grfInheritance = if directory {
            SUB_CONTAINERS_AND_OBJECTS_INHERIT
        } else {
            NO_INHERITANCE
        };
        access.Trustee = TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: 0,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: sid.cast(),
        };
        let mut new_dacl = null_mut();
        let result = unsafe { SetEntriesInAclW(1, &access, old_dacl, &mut new_dacl) };
        if result != ERROR_SUCCESS {
            unsafe { LocalFree(descriptor) };
            return Err(io::Error::from_raw_os_error(result as i32));
        }
        let result = unsafe {
            SetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                new_dacl,
                null_mut(),
            )
        };
        unsafe {
            LocalFree(new_dacl as *mut _);
            LocalFree(descriptor);
        }
        if result == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(result as i32))
        }
    }

    fn create_app_container_process<S: AsRef<OsStr>>(
        application: &Path,
        arguments: &[S],
        sid: PSID,
    ) -> io::Result<(File, File, u32, HANDLE)> {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: null_mut(),
            bInheritHandle: 1,
        };
        let mut child_stdin = null_mut();
        let mut parent_stdin = null_mut();
        let mut parent_stdout = null_mut();
        let mut child_stdout = null_mut();
        unsafe {
            if CreatePipe(&mut child_stdin, &mut parent_stdin, &attributes, 0) == 0 {
                return Err(io::Error::last_os_error());
            }
            if CreatePipe(&mut parent_stdout, &mut child_stdout, &attributes, 0) == 0 {
                let error = io::Error::last_os_error();
                close(&[child_stdin, parent_stdin]);
                return Err(error);
            }
            if SetHandleInformation(parent_stdin, HANDLE_FLAG_INHERIT, 0) == 0
                || SetHandleInformation(parent_stdout, HANDLE_FLAG_INHERIT, 0) == 0
            {
                let error = io::Error::last_os_error();
                close(&[child_stdin, parent_stdin, parent_stdout, child_stdout]);
                return Err(error);
            }
        }
        let nul = nuls().map_err(|error| {
            close(&[child_stdin, parent_stdin, parent_stdout, child_stdout]);
            error
        })?;

        let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = child_stdin;
        startup.StartupInfo.hStdOutput = child_stdout;
        startup.StartupInfo.hStdError = nul;

        let mut size = 0usize;
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), 3, 0, &mut size);
        }
        let mut list_buffer = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
        let list = list_buffer.as_mut_ptr().cast::<c_void>();
        unsafe {
            if InitializeProcThreadAttributeList(list, 3, 0, &mut size) == 0 {
                close(&[child_stdin, parent_stdin, parent_stdout, child_stdout, nul]);
                return Err(io::Error::last_os_error());
            }
        }
        let capabilities = SECURITY_CAPABILITIES {
            AppContainerSid: sid,
            Capabilities: null_mut(),
            CapabilityCount: 0,
            Reserved: 0,
        };
        let mitigation_policy = APP_CONTAINER_MITIGATION_POLICY;
        let child_process_policy = PROCESS_CREATION_CHILD_PROCESS_RESTRICTED;
        let updated = unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                (&capabilities as *const SECURITY_CAPABILITIES).cast(),
                std::mem::size_of::<SECURITY_CAPABILITIES>(),
                null_mut(),
                null(),
            ) != 0
                && UpdateProcThreadAttribute(
                    list,
                    0,
                    PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY as usize,
                    (&mitigation_policy as *const u64).cast(),
                    std::mem::size_of::<u64>(),
                    null_mut(),
                    null(),
                ) != 0
                && UpdateProcThreadAttribute(
                    list,
                    0,
                    PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY as usize,
                    (&child_process_policy as *const u32).cast(),
                    std::mem::size_of::<u32>(),
                    null_mut(),
                    null(),
                ) != 0
        };
        if !updated {
            let error = io::Error::last_os_error();
            unsafe { DeleteProcThreadAttributeList(list) };
            close(&[child_stdin, parent_stdin, parent_stdout, child_stdout, nul]);
            return Err(error);
        }
        startup.lpAttributeList = list;

        let mut application_wide: Vec<u16> = application.as_os_str().encode_wide().collect();
        application_wide.push(0);
        let mut wide = match build_windows_command_line(application, arguments) {
            Ok(wide) => wide,
            Err(error) => {
                unsafe { DeleteProcThreadAttributeList(list) };
                close(&[child_stdin, parent_stdin, parent_stdout, child_stdout, nul]);
                return Err(error);
            }
        };
        let system_dir = std::env::var_os("SystemRoot")
            .map(|root| PathBuf::from(root).join("System32"))
            .unwrap_or_else(|| PathBuf::from("C:\\Windows\\System32"));
        let system_dir = match U16CString::from_os_str(system_dir.as_os_str()) {
            Ok(dir) => dir,
            Err(error) => {
                unsafe { DeleteProcThreadAttributeList(list) };
                close(&[child_stdin, parent_stdin, parent_stdout, child_stdout, nul]);
                return Err(io::Error::new(io::ErrorKind::InvalidInput, error));
            }
        };
        let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let created = unsafe {
            CreateProcessW(
                application_wide.as_ptr(),
                wide.as_mut_ptr(),
                null(),
                null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT | DETACHED_PROCESS,
                null(),
                system_dir.as_ptr(),
                &startup.StartupInfo,
                &mut process,
            )
        };
        let create_error = unsafe { GetLastError() };
        unsafe {
            DeleteProcThreadAttributeList(list);
            close(&[child_stdin, child_stdout, nul]);
        }
        if created == 0 {
            close(&[parent_stdin, parent_stdout]);
            return Err(io::Error::from_raw_os_error(create_error as i32));
        }
        unsafe { CloseHandle(process.hThread) };
        let stdin = unsafe { File::from_raw_handle(parent_stdin as RawHandle) };
        let stdout = unsafe { File::from_raw_handle(parent_stdout as RawHandle) };
        Ok((stdin, stdout, process.dwProcessId, process.hProcess))
    }

    fn create_job(process: HANDLE) -> io::Result<HANDLE> {
        unsafe {
            let job = CreateJobObjectW(null(), null());
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
                || AssignProcessToJobObject(job, process) == 0
            {
                let error = io::Error::last_os_error();
                CloseHandle(job);
                return Err(error);
            }
            Ok(job)
        }
    }

    fn nuls() -> io::Result<HANDLE> {
        let name = U16CString::from_str("NUL")
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: null_mut(),
            bInheritHandle: 1,
        };
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                &attributes,
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(handle)
        }
    }

    fn close(handles: &[HANDLE]) {
        for handle in handles {
            if !handle.is_null() && *handle != INVALID_HANDLE_VALUE {
                unsafe { CloseHandle(*handle) };
            }
        }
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
         (allow file-write* (literal \"/dev/null\"))\n",
    );
    if paths.allow_unix_socket {
        profile.push_str(
            "(allow network-inbound (local unix-socket))\n\
             (allow network-outbound (local unix-socket))\n\
             (allow network-bind (local unix-socket))\n",
        );
    }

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
    /// 3. When `allow_unix_socket` is `true`, permits `socket(AF_UNIX, ...)`
    ///    and returns `EPERM` for all other address families. When `false`
    ///    (`--stdio` mode), `socket_nr` should be in `denied_syscalls` and no
    ///    `AF_UNIX` exception is emitted.
    /// 4. Allows all other syscalls.
    pub fn build(
        audit_arch: u32,
        socket_nr: u32,
        allow_unix_socket: bool,
        denied_syscalls: &[u32],
    ) -> Vec<SockFilter> {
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

        let d = denied_syscalls.len();
        if !allow_unix_socket {
            let allow_idx = 4 + d;
            let deny_idx = 4 + d + 1;
            for (i, &nr) in denied_syscalls.iter().enumerate() {
                let cur = 4 + i;
                let jump_to_deny =
                    u8::try_from(deny_idx - (cur + 1)).expect("seccomp filter too long");
                prog.push(SockFilter {
                    code: BPF_JMP | BPF_JEQ | BPF_K,
                    jt: jump_to_deny,
                    jf: 0,
                    k: nr,
                });
            }
            prog.push(SockFilter {
                code: BPF_RET | BPF_K,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ALLOW,
            });
            prog.push(SockFilter {
                code: BPF_RET | BPF_K,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ERRNO | EPERM,
            });
            debug_assert_eq!(prog.len(), deny_idx + 1);
            debug_assert_eq!(prog[allow_idx].k, SECCOMP_RET_ALLOW);
            return prog;
        }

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

        let sock_cur = 4 + d;
        let jump_to_allow_from_sock =
            u8::try_from(allow_idx - (sock_cur + 1)).expect("seccomp jump");
        prog.push(SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 0,
            jf: jump_to_allow_from_sock,
            k: socket_nr,
        });
        prog.push(SockFilter {
            code: BPF_LD | BPF_W | BPF_ABS,
            jt: 0,
            jf: 0,
            k: OFFSET_ARG0_LO,
        });
        prog.push(SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 1,
            jf: 0,
            k: AF_UNIX,
        });
        prog.push(SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ERRNO | EPERM,
        });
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
        let zero_core = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let _ = unsafe { libc::setrlimit(libc::RLIMIT_CORE, &zero_core) };

        let mut status = SandboxStatus::default();

        let zero_core = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let _ = unsafe { libc::setrlimit(libc::RLIMIT_CORE, &zero_core) };

        if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } == 0 {
            status.dumpable_cleared = true;
        } else {
            status.notes.push(format!(
                "PR_SET_DUMPABLE failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } == 0 {
            status.no_new_privs = true;
        } else {
            status.notes.push(format!(
                "PR_SET_NO_NEW_PRIVS failed: {}",
                std::io::Error::last_os_error()
            ));
            return status;
        }

        match apply_landlock(paths) {
            Ok(abi) => status.landlock_abi = Some(abi),
            Err(note) => status.notes.push(note),
        }

        match apply_seccomp(paths.allow_unix_socket) {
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

    fn apply_seccomp(allow_unix_socket: bool) -> Result<(), String> {
        const SECCOMP_SET_MODE_FILTER: libc::c_ulong = 1;
        const SECCOMP_FILTER_FLAG_TSYNC: libc::c_ulong = 1;

        #[cfg(target_arch = "x86_64")]
        let (arch, sys_seccomp, socket_nr, base_denied, socket_denied): (
            u32,
            libc::c_long,
            u32,
            &[u32],
            &[u32],
        ) = (
            seccomp_bpf::AUDIT_ARCH_X86_64,
            317, // seccomp
            41,  // socket
            &[
                57,  // fork
                58,  // vfork
                59,  // execve
                322, // execveat
                101, // ptrace
                165, // mount
                272, // unshare
                308, // setns
                321, // bpf
                425, // io_uring_setup
                426, // io_uring_enter
                427, // io_uring_register
                323, // userfaultfd
                246, // kexec_load
                320, // kexec_file_load
                175, // init_module
                313, // finit_module
                310, // process_vm_readv
                311, // process_vm_writev
            ],
            &[
                41,  // socket
                42,  // connect
                43,  // accept
                49,  // bind
                50,  // listen
                53,  // socketpair
                288, // accept4
            ],
        );
        #[cfg(target_arch = "aarch64")]
        let (arch, sys_seccomp, socket_nr, base_denied, socket_denied): (
            u32,
            libc::c_long,
            u32,
            &[u32],
            &[u32],
        ) = (
            seccomp_bpf::AUDIT_ARCH_AARCH64,
            277, // seccomp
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
                426, // io_uring_enter
                427, // io_uring_register
                282, // userfaultfd
                104, // kexec_load
                294, // kexec_file_load
                105, // init_module
                273, // finit_module
                270, // process_vm_readv
                271, // process_vm_writev
            ],
            &[
                198, // socket
                199, // socketpair
                200, // bind
                201, // listen
                202, // accept
                203, // connect
                242, // accept4
            ],
        );
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            let _ = allow_unix_socket;
            return Err("seccomp unsupported on this Linux architecture".into());
        }

        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            let mut denied = base_denied.to_vec();
            if !allow_unix_socket {
                denied.extend_from_slice(socket_denied);
            }
            let filter = seccomp_bpf::build(arch, socket_nr, allow_unix_socket, &denied);
            let prog = SockFprog {
                len: u16::try_from(filter.len()).map_err(|_| "seccomp filter overflow")?,
                filter: filter.as_ptr(),
            };
            // Sync the filter across every thread (including any background
            // thread left behind by keyring warmup before sandboxing).
            let res = unsafe {
                libc::syscall(
                    sys_seccomp,
                    SECCOMP_SET_MODE_FILTER,
                    SECCOMP_FILTER_FLAG_TSYNC,
                    &prog as *const SockFprog,
                )
            };
            if res == 0 {
                return Ok(());
            }
            if res > 0 {
                return Err(format!("seccomp TSYNC conflict on thread {res}"));
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOSYS) {
                let res = unsafe {
                    libc::prctl(
                        libc::PR_SET_SECCOMP,
                        libc::SECCOMP_MODE_FILTER,
                        &prog as *const SockFprog,
                    )
                };
                if res == 0 {
                    return Ok(());
                }
                return Err(format!(
                    "PR_SET_SECCOMP failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Err(format!("seccomp(TSYNC) failed: {err}"))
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
        let zero_core = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let _ = unsafe { libc::setrlimit(libc::RLIMIT_CORE, &zero_core) };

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
            allow_unix_socket: true,
        };
        let profile = build_macos_profile(&paths);
        assert!(profile.starts_with("(version 1)\n(deny default)\n"));
        assert!(profile.contains("(subpath \"/opt/sweet/share\")"));
        assert!(profile.contains("(subpath \"/Users/test/Library/Application Support/SweetIME\")"));
        assert!(profile.contains("(literal \"/tmp/sweet-ime-core-abc\")"));
        assert!(profile.contains("(literal \"/private/tmp/sweet-ime-core-abc\")"));
        assert!(profile.contains("(allow network-inbound (local unix-socket))"));
        assert!(!profile.contains("process-exec"));
        assert!(!profile.contains("network-outbound (remote"));
    }

    #[test]
    fn macos_stdio_profile_omits_all_network_rules() {
        let paths = SandboxPaths {
            read_only: vec![PathBuf::from("/opt/sweet/share")],
            read_write: vec![PathBuf::from(
                "/Users/test/Library/Application Support/SweetIME",
            )],
            unix_socket: None,
            allow_unix_socket: false,
        };
        let profile = build_macos_profile(&paths);
        assert!(profile.starts_with("(version 1)\n(deny default)\n"));
        assert!(!profile.contains("network-"));
        assert!(!profile.contains("process-exec"));
    }

    #[test]
    fn seccomp_bpf_program_has_valid_jump_targets() {
        for (arch, sock_nr) in [
            (seccomp_bpf::AUDIT_ARCH_X86_64, 41),
            (seccomp_bpf::AUDIT_ARCH_AARCH64, 198),
        ] {
            let prog = seccomp_bpf::build(arch, sock_nr, true, &[59, 101, 322]);
            let deny_idx = prog.len() - 2;
            let allow_idx = prog.len() - 1;
            assert_eq!(prog[1].k, arch);
            assert_eq!(
                prog[deny_idx].k,
                seccomp_bpf::SECCOMP_RET_ERRNO | seccomp_bpf::EPERM
            );
            assert_eq!(prog[allow_idx].k, seccomp_bpf::SECCOMP_RET_ALLOW);
            for i in 4..7 {
                assert_eq!(i + 1 + prog[i].jt as usize, deny_idx);
            }

            let strict = seccomp_bpf::build(arch, sock_nr, false, &[59, 101, sock_nr]);
            let strict_allow = strict.len() - 2;
            let strict_deny = strict.len() - 1;
            assert_eq!(strict[1].k, arch);
            assert_eq!(strict[strict_allow].k, seccomp_bpf::SECCOMP_RET_ALLOW);
            assert_eq!(
                strict[strict_deny].k,
                seccomp_bpf::SECCOMP_RET_ERRNO | seccomp_bpf::EPERM
            );
            for i in 4..7 {
                assert_eq!(i + 1 + strict[i].jt as usize, strict_deny);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_command_line_quoting_handles_spaces_quotes_and_backslashes() {
        use std::ffi::OsStr;

        let wide = windows_app_container::build_windows_command_line(
            Path::new(r"C:\Program Files\Sweet IME\sweet-core-server.exe"),
            &[
                OsStr::new("--stdio"),
                OsStr::new("--dict"),
                OsStr::new(r#"C:\dir with space\a"b\"#),
            ],
        )
        .unwrap();
        assert_eq!(wide.last(), Some(&0));
        let rendered = String::from_utf16_lossy(&wide[..wide.len() - 1]);
        assert_eq!(
            rendered,
            r#""C:\Program Files\Sweet IME\sweet-core-server.exe" --stdio --dict "C:\dir with space\a\"b\\""#
        );
    }

    /// Child entrypoint invoked inside an AppContainer by
    /// `windows_app_container_enforces_mitigation_policies`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn app_container_child_probe() {
        use std::io::{Read, Write};

        assert!(is_current_process_app_container());
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(b"ready\n").unwrap();
        stdout.flush().unwrap();
        let mut byte = [0u8; 1];
        let _ = std::io::stdin().read(&mut byte);
    }

    #[cfg(windows)]
    #[test]
    fn windows_app_container_enforces_mitigation_policies() {
        use std::ffi::OsStr;
        use std::io::{BufRead, BufReader, Write};
        use windows_sys::Win32::System::Threading::{
            GetProcessMitigationPolicy, ProcessChildProcessPolicy, ProcessDynamicCodePolicy,
            ProcessImageLoadPolicy, ProcessStrictHandleCheckPolicy, ProcessSystemCallDisablePolicy,
        };

        let exe = std::env::current_exe().unwrap();
        let paths = SandboxPaths {
            read_only: vec![exe.clone()],
            read_write: Vec::new(),
            unix_socket: None,
            allow_unix_socket: false,
        };
        let mut child = windows_app_container::spawn_app_container(
            &exe,
            &[
                OsStr::new("--exact"),
                OsStr::new("sandbox::tests::app_container_child_probe"),
                OsStr::new("--ignored"),
                OsStr::new("--nocapture"),
            ],
            &paths,
        )
        .expect("spawn_app_container failed");

        assert_eq!(is_process_app_container(child.pid()), Some(true));

        let mut reader = BufReader::new(&child.stdout);
        let mut line = String::new();
        let mut output = String::new();
        let mut ready = false;
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            output.push_str(&line);
            if line.trim() == "ready" {
                ready = true;
                break;
            }
            line.clear();
        }
        if !ready {
            use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
            unsafe { WaitForSingleObject(child.process_handle(), 2000) };
            let mut exit_code = 0u32;
            unsafe { GetExitCodeProcess(child.process_handle(), &mut exit_code) };
            panic!(
                "AppContainer child did not report ready (exit=0x{exit_code:08x}, stdout={output:?})"
            );
        }

        let query = |policy: i32| -> u32 {
            let mut flags = 0u32;
            let ok = unsafe {
                GetProcessMitigationPolicy(
                    child.process_handle(),
                    policy,
                    (&mut flags as *mut u32).cast(),
                    std::mem::size_of::<u32>(),
                )
            };
            assert_ne!(ok, 0, "GetProcessMitigationPolicy({policy}) failed");
            flags
        };

        assert_ne!(query(ProcessStrictHandleCheckPolicy) & 1, 0);
        assert_ne!(query(ProcessSystemCallDisablePolicy) & 1, 0);
        assert_ne!(query(ProcessDynamicCodePolicy) & 1, 0);
        assert_eq!(query(ProcessImageLoadPolicy) & 0b11, 0b11);
        assert_ne!(query(ProcessChildProcessPolicy) & 1, 0);

        let _ = child.stdin.write_all(b"x");
        let _ = child.stdin.flush();
    }

    #[test]
    fn status_summary_includes_active_layers() {
        let status = SandboxStatus {
            app_container: true,
            ..SandboxStatus::default()
        };
        assert_eq!(status.summary(), "app_container=1");
        assert_eq!(SandboxStatus::default().summary(), "none");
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
                allow_unix_socket: false,
            });
            let ok_file = allowed.join("probe.txt");
            if std::fs::write(&ok_file, "hello").is_err()
                || std::fs::read_to_string(&ok_file).as_deref() != Ok("hello")
            {
                unsafe { libc::_exit(10) };
            }
            if (status.seccomp || status.seatbelt)
                && std::net::TcpListener::bind("127.0.0.1:0").is_ok()
            {
                unsafe { libc::_exit(11) };
            }
            if (status.seccomp || status.seatbelt)
                && std::process::Command::new("/bin/true").status().is_ok()
            {
                unsafe { libc::_exit(12) };
            }
            if (status.landlock_abi.is_some() || status.seatbelt)
                && std::fs::read_to_string(&secret_file).is_ok()
            {
                unsafe { libc::_exit(13) };
            }
            if (status.seccomp || status.seatbelt)
                && std::os::unix::net::UnixListener::bind(allowed.join("blocked.sock")).is_ok()
            {
                unsafe { libc::_exit(14) };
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
