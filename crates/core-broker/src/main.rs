//! The WAI version of the v2.0.0 core: a medium-IL broker owns the named
//! pipe and forwards framed requests to an AppContainer `sweet-core-server
//! --stdio`. The broker never parses dictionaries or models.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("sweet-core-broker is Windows-only");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() {
    if let Err(error) = run() {
        eprintln!("sweet-core-broker: {error}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::{OsStr, c_void};
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};
    use std::sync::Mutex;

    use sweet_core_ipc::{
        CALL_TIMEOUT, READ_TIMEOUT, Request, Response, Server, deadline_after, deadline_handle,
        is_app_container_process, read_json, write_json,
    };
    use widestring::U16CString;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_SUCCESS, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, LocalFree,
        SetHandleInformation,
    };
    use windows_sys::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, SE_FILE_OBJECT, SetEntriesInAclW,
        SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::Isolation::{
        CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, FreeSid, NO_INHERITANCE, PSID, SECURITY_ATTRIBUTES,
        SECURITY_CAPABILITIES, SUB_CONTAINERS_AND_OBJECTS_INHERIT,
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
        CREATE_NO_WINDOW, CreateProcessW, DeleteProcThreadAttributeList,
        EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList,
        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
        STARTUPINFOEXW, UpdateProcThreadAttribute,
    };

    const APP_CONTAINER_NAME: &str = "SweetIME.Core";
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const GENERIC_EXECUTE: u32 = 0x2000_0000;
    const DELETE: u32 = 0x0001_0000;

    pub fn run() -> io::Result<()> {
        let server = match Server::bind_for_app_container() {
            Ok(server) => server,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
            Err(error) => return Err(error),
        };
        let core = Mutex::new(spawn_core()?);
        loop {
            let mut connection = match server.accept() {
                Ok(connection) => connection,
                Err(_) => continue,
            };
            // A client that connects and sends nothing must not hold the
            // broker. The guard cancels this thread's blocking read.
            let read_deadline = deadline_handle(connection.raw_handle(), READ_TIMEOUT);
            let request = match connection.receive() {
                Ok(request) => request,
                Err(error) => {
                    crate::log(&format!("WAI client read: {error}"));
                    continue;
                }
            };
            drop(read_deadline);

            // The pipe DACL grants every AppContainer. The TSF runs inside
            // the host app, so an AppContainer cannot prove that it is the
            // TSF; keep the dangerous requests away from that boundary.
            let app_container = connection
                .peer_pid()
                .and_then(is_app_container_process)
                .unwrap_or(false);
            if app_container && sensitive_for_app_container(&request) {
                let write_deadline = deadline_handle(connection.raw_handle(), CALL_TIMEOUT);
                let _ = connection.respond(&Response::Error(
                    "this request is not permitted for an AppContainer client".into(),
                ));
                drop(write_deadline);
                crate::log("WAI client: rejected a sensitive request from an AppContainer");
                continue;
            }

            let shutdown = matches!(request, Request::Shutdown);
            let core_deadline = deadline_after(CALL_TIMEOUT);
            let mut replace_core = false;
            let response = {
                let mut core = core.lock().unwrap_or_else(|e| e.into_inner());
                match core.request(&request) {
                    Ok(response) => response,
                    Err(error) if core_deadline.expired() => {
                        replace_core = true;
                        Response::Error(format!("WAI core timed out: {error}"))
                    }
                    Err(error) => Response::Error(format!("WAI core: {error}")),
                }
            };
            drop(core_deadline);
            let write_deadline = deadline_handle(connection.raw_handle(), CALL_TIMEOUT);
            let _ = connection.respond(&response);
            drop(write_deadline);
            if replace_core {
                crate::log("WAI core timed out; restarting it");
                let mut core = core.lock().unwrap_or_else(|e| e.into_inner());
                *core = spawn_core()?;
            }
            if shutdown {
                return Ok(());
            }
        }
    }

    /// Requests that an AppContainer must not send. The TSF also sends
    /// `Learn`; UWP learning is disabled by this policy. `ApplyOptions` stays
    /// allowed so UWP settings still reach the core; it can only change
    /// conversion options, not stop the core or write learning data.
    pub(crate) fn sensitive_for_app_container(request: &Request) -> bool {
        matches!(request, Request::Shutdown | Request::Learn { .. })
    }

    struct Core {
        stdin: File,
        stdout: File,
        process: HANDLE,
        _job: HANDLE,
    }

    impl Core {
        fn request(&mut self, request: &Request) -> io::Result<Response> {
            write_json(&mut self.stdin, request)?;
            read_json(&mut self.stdout)
        }
    }

    impl Drop for Core {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.process);
                let _ = CloseHandle(self._job);
            }
        }
    }

    fn spawn_core() -> io::Result<Core> {
        let config = sweet_engine::paths::config_dir()
            .ok_or_else(|| io::Error::other("no config directory"))?;
        let data =
            sweet_engine::paths::data_dir().ok_or_else(|| io::Error::other("no data directory"))?;
        std::fs::create_dir_all(&config)?;
        std::fs::create_dir_all(&data)?;
        let sid = app_container_sid()?;
        let result = (|| {
            allow_dir(&config, sid)?;
            allow_dir(&data, sid)?;
            let dictionary = dictionary_paths()
                .into_iter()
                .find(|path| path.is_file())
                .ok_or_else(|| io::Error::other("no system.dict found"))?;
            if !is_system_path(&dictionary) {
                allow_file(&dictionary, sid)?;
            }
            let core = core_path()?;
            if let Some(dir) = core.parent()
                && !is_system_path(dir)
            {
                allow_dir(dir, sid)?;
            }
            let command_line = format!(
                "--stdio --dict \"{}\" --data-dir \"{}\" --config-dir \"{}\"",
                dictionary.display(),
                data.display(),
                config.display()
            );
            let (stdin, stdout, process) = create_app_container_process(&core, &command_line, sid)?;
            let job = create_job(process).map_err(|error| {
                unsafe { CloseHandle(process) };
                error
            })?;
            Ok(Core {
                stdin,
                stdout,
                process,
                _job: job,
            })
        })();
        unsafe { FreeSid(sid) };
        result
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

    fn core_path() -> io::Result<PathBuf> {
        if let Some(path) = std::env::var_os("SWEET_IME_CORE_BINARY") {
            return Ok(PathBuf::from(path));
        }
        let exe = std::env::current_exe()?;
        let dir = exe
            .parent()
            .ok_or_else(|| io::Error::other("no broker directory"))?;
        let path = dir.join("sweet-core-server.exe");
        if path.is_file() {
            Ok(path)
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing {}", path.display()),
            ))
        }
    }

    fn dictionary_paths() -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Ok(path) = std::env::var("SWEET_IME_DICT") {
            paths.push(PathBuf::from(path));
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            paths.push(dir.join("system.dict"));
            paths.push(dir.join("data").join("system.dict"));
        }
        if let Some(dir) = sweet_engine::paths::data_dir() {
            paths.push(dir.join("system.dict"));
        }
        if let Some(dir) = option_env!("SWEET_IME_DATADIR") {
            paths.push(PathBuf::from(dir).join("system.dict"));
        }
        paths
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

    fn allow_dir(path: &Path, sid: PSID) -> io::Result<()> {
        std::fs::create_dir_all(path)?;
        allow(path, sid, true)
    }

    fn allow_file(path: &Path, sid: PSID) -> io::Result<()> {
        allow(path, sid, false)
    }

    fn allow(path: &Path, sid: PSID, directory: bool) -> io::Result<()> {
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
        access.grfAccessPermissions = GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE | DELETE;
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

    fn create_app_container_process(
        application: &Path,
        arguments: &str,
        sid: PSID,
    ) -> io::Result<(File, File, HANDLE)> {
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
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
        }
        let mut list_buffer = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
        let list = list_buffer.as_mut_ptr().cast::<c_void>();
        unsafe {
            if InitializeProcThreadAttributeList(list, 1, 0, &mut size) == 0 {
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
        let updated = unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                (&capabilities as *const SECURITY_CAPABILITIES).cast(),
                std::mem::size_of::<SECURITY_CAPABILITIES>(),
                null_mut(),
                null(),
            )
        };
        if updated == 0 {
            unsafe { DeleteProcThreadAttributeList(list) };
            close(&[child_stdin, parent_stdin, parent_stdout, child_stdout, nul]);
            return Err(io::Error::last_os_error());
        }
        startup.lpAttributeList = list;

        let mut application_wide: Vec<u16> = application.as_os_str().encode_wide().collect();
        application_wide.push(0);
        let mut wide: Vec<u16> =
            OsStr::new(&format!("\"{}\" {}", application.display(), arguments))
                .encode_wide()
                .collect();
        wide.push(0);
        let system_dir = std::env::var_os("SystemRoot")
            .map(|root| PathBuf::from(root).join("System32"))
            .unwrap_or_else(|| PathBuf::from("C:\\Windows\\System32"));
        let system_dir = U16CString::from_os_str(system_dir.as_os_str())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let created = unsafe {
            CreateProcessW(
                application_wide.as_ptr(),
                wide.as_mut_ptr(),
                null(),
                null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW,
                null(),
                system_dir.as_ptr(),
                &startup.StartupInfo,
                &mut process,
            )
        };
        let create_error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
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
        Ok((stdin, stdout, process.hProcess))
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

#[cfg(windows)]
fn log(message: &str) {
    use std::io::Write;

    #[cfg(debug_assertions)]
    eprintln!("sweet-core-broker: {message}");
    let Some(dir) = sweet_engine::paths::data_dir() else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("core-broker.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 256 * 1024) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{message}");
    }
}

#[cfg(windows)]
use win::run;

#[cfg(all(test, windows))]
mod tests {
    use super::win::sensitive_for_app_container;
    use sweet_core_ipc::{CoreOptions, Request};

    fn options() -> CoreOptions {
        CoreOptions {
            private_mode: false,
            neural: true,
            learning: true,
            english_words: true,
            english_katakana: true,
            auto_low_load: false,
        }
    }

    #[test]
    fn app_container_cannot_stop_or_teach_the_core() {
        assert!(sensitive_for_app_container(&Request::Shutdown));
        assert!(sensitive_for_app_container(&Request::Learn {
            reading: "かな".into(),
            surface: "仮名".into(),
        }));
        assert!(!sensitive_for_app_container(&Request::ApplyOptions(options())));
        assert!(!sensitive_for_app_container(&Request::Hello));
        assert!(!sensitive_for_app_container(&Request::Status));
        assert!(!sensitive_for_app_container(&Request::Convert {
            text: "kana".into(),
            boundaries: Vec::new(),
            n: 1,
        }));
    }
}
