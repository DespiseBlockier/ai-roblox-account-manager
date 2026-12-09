//! Windows process, mutex and signature helpers. Non-Windows builds get inert stand-ins so the
//! UI can be type-checked and previewed on Linux.

use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Security::Cryptography::*;
    use windows_sys::Win32::Security::WinTrust::*;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    use windows_sys::Win32::System::Threading::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    pub fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    pub struct NamedMutex(HANDLE);
    unsafe impl Send for NamedMutex {}
    unsafe impl Sync for NamedMutex {}

    impl NamedMutex {
        /// Creates and owns a named mutex; None when another process already created it.
        pub fn acquire(name: &str) -> Option<NamedMutex> {
            let name = wide(name.as_ref());
            unsafe {
                let handle = CreateMutexW(std::ptr::null(), 1, name.as_ptr());
                if handle.is_null() {
                    return None;
                }
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    CloseHandle(handle);
                    return None;
                }
                Some(NamedMutex(handle))
            }
        }
    }
    impl Drop for NamedMutex {
        fn drop(&mut self) {
            unsafe {
                ReleaseMutex(self.0);
                CloseHandle(self.0);
            }
        }
    }

    struct Handle(HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    fn open(pid: u32, access: u32) -> Option<Handle> {
        let h = unsafe { OpenProcess(access, 0, pid) };
        (!h.is_null()).then_some(Handle(h))
    }

    fn image(h: &Handle) -> Option<PathBuf> {
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        if unsafe { QueryFullProcessImageNameW(h.0, 0, buf.as_mut_ptr(), &mut len) } == 0 {
            return None;
        }
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    }

    fn processes() -> Vec<(u32, String)> {
        let mut out = Vec::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return out;
            }
            let snap = Handle(snap);
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut ok = Process32FirstW(snap.0, &mut entry);
            while ok != 0 {
                let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                out.push((entry.th32ProcessID, String::from_utf16_lossy(&entry.szExeFile[..end])));
                ok = Process32NextW(snap.0, &mut entry);
            }
        }
        out
    }

    pub fn is_running(exe_name: &str) -> bool {
        processes().iter().any(|(_, n)| n.eq_ignore_ascii_case(exe_name))
    }

    /// Stops every process whose image lives inside `folder` (e.g. RobloxCrashHandler).
    pub fn stop_processes_inside(folder: &Path) {
        let prefix = format!("{}\\", folder.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase());
        let me = std::process::id();
        for (pid, _) in processes() {
            if pid == me || pid == 0 {
                continue;
            }
            let Some(h) = open(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE) else { continue };
            let Some(path) = image(&h) else { continue };
            if path.to_string_lossy().to_lowercase().starts_with(&prefix) {
                unsafe {
                    TerminateProcess(h.0, 1);
                    WaitForSingleObject(h.0, 2000);
                }
            }
        }
    }

    const TICKS_AT_FILETIME_EPOCH: i64 = 504_911_232_000_000_000;

    /// Process start time in .NET UTC ticks (matches the C# updater's argument format).
    pub fn start_ticks(pid: u32) -> Option<i64> {
        let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
        let (mut c, mut e, mut k, mut u) = unsafe { std::mem::zeroed::<(FILETIME, FILETIME, FILETIME, FILETIME)>() };
        if unsafe { GetProcessTimes(h.0, &mut c, &mut e, &mut k, &mut u) } == 0 {
            return None;
        }
        Some((((c.dwHighDateTime as u64) << 32 | c.dwLowDateTime as u64) as i64) + TICKS_AT_FILETIME_EPOCH)
    }

    pub fn process_image(pid: u32) -> Option<PathBuf> {
        image(&open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?)
    }

    /// Waits for a process to exit. Ok(true) when it exited (or was already gone).
    pub fn wait_exit(pid: u32, timeout: Duration) -> bool {
        let Some(h) = open(pid, PROCESS_SYNCHRONIZE) else { return true };
        unsafe { WaitForSingleObject(h.0, timeout.as_millis().min(u32::MAX as u128 - 1) as u32) == WAIT_OBJECT_0 }
    }

    pub fn message_box(title: &str, text: &str, error: bool) {
        let (t, m) = (wide(title.as_ref()), wide(text.as_ref()));
        unsafe { MessageBoxW(std::ptr::null_mut(), m.as_ptr(), t.as_ptr(), if error { MB_ICONERROR } else { MB_ICONINFORMATION } | MB_OK) };
    }

    #[link(name = "wintrust")]
    unsafe extern "system" {
        fn WTHelperProvDataFromStateData(state: HANDLE) -> *mut std::ffi::c_void;
        fn WTHelperGetProvSignerFromChain(data: *mut std::ffi::c_void, signer: u32, counter: BOOL, counter_index: u32) -> *mut CRYPT_PROVIDER_SGNR;
    }

    /// WinVerifyTrust (Authenticode chain + digest) and a "Roblox Corporation" signer.
    pub fn is_signed_by_roblox(file: &Path) -> bool {
        let path = wide(file.as_os_str());
        let mut info: WINTRUST_FILE_INFO = unsafe { std::mem::zeroed() };
        info.cbStruct = std::mem::size_of::<WINTRUST_FILE_INFO>() as u32;
        info.pcwszFilePath = path.as_ptr();
        let mut data: WINTRUST_DATA = unsafe { std::mem::zeroed() };
        data.cbStruct = std::mem::size_of::<WINTRUST_DATA>() as u32;
        data.dwUIChoice = WTD_UI_NONE;
        data.fdwRevocationChecks = WTD_REVOKE_NONE;
        data.dwUnionChoice = WTD_CHOICE_FILE;
        data.dwStateAction = WTD_STATEACTION_VERIFY;
        data.Anonymous.pFile = &mut info;
        let mut policy = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let window = INVALID_HANDLE_VALUE as HWND;
        unsafe {
            let mut result = WinVerifyTrust(window, &mut policy, &mut data as *mut _ as *mut _) == 0;
            if result {
                result = (|| {
                    let provider = WTHelperProvDataFromStateData(data.hWVTStateData);
                    if provider.is_null() {
                        return false;
                    }
                    let signer = WTHelperGetProvSignerFromChain(provider, 0, 0, 0);
                    if signer.is_null() {
                        return false;
                    }
                    let cert = WTHelperGetProvCertFromChain(signer, 0);
                    if cert.is_null() || (*cert).pCert.is_null() {
                        return false;
                    }
                    let mut buf = [0u16; 256];
                    let len = CertGetNameStringW((*cert).pCert, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, std::ptr::null(), buf.as_mut_ptr(), buf.len() as u32);
                    len > 1 && String::from_utf16_lossy(&buf[..len as usize - 1]) == "Roblox Corporation"
                })();
            }
            data.dwStateAction = WTD_STATEACTION_CLOSE;
            WinVerifyTrust(window, &mut policy, &mut data as *mut _ as *mut _);
            result
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub struct NamedMutex;
    impl NamedMutex {
        pub fn acquire(_name: &str) -> Option<NamedMutex> {
            Some(NamedMutex)
        }
    }
    pub fn is_running(_exe_name: &str) -> bool {
        false
    }
    pub fn stop_processes_inside(_folder: &Path) {}
    pub fn start_ticks(_pid: u32) -> Option<i64> {
        Some(0)
    }
    pub fn process_image(_pid: u32) -> Option<PathBuf> {
        std::env::current_exe().ok()
    }
    pub fn wait_exit(_pid: u32, timeout: Duration) -> bool {
        std::thread::sleep(timeout.min(Duration::from_millis(10)));
        true
    }
    pub fn message_box(title: &str, text: &str, _error: bool) {
        eprintln!("{title}: {text}");
    }
    pub fn is_signed_by_roblox(_file: &Path) -> bool {
        false
    }
}

pub use imp::*;

/// The folder holding the running executable (portable layout: Data lives beside it).
pub fn app_root() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_else(|| PathBuf::from("."))
}

/// The native window handle of a GPUI window (HWND on Windows).
pub fn hwnd_of(window: &gpui_kit::Window) -> Option<isize> {
    use raw_window_handle::HasWindowHandle;
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        #[cfg(windows)]
        raw_window_handle::RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

/// Shows and restores a window created hidden (helper browsers).
pub fn show_native(hwnd: isize) {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::*;
        if hwnd != 0 {
            let h = hwnd as windows_sys::Win32::Foundation::HWND;
            ShowWindow(h, if IsIconic(h) != 0 { SW_RESTORE } else { SW_SHOW });
            SetForegroundWindow(h);
        }
    }
    #[cfg(not(windows))]
    let _ = hwnd;
}

/// The per-device browser-data folder key (Windows NetBIOS name + user SID).
pub fn device_key() -> String {
    #[cfg(windows)]
    {
        ram_core::platform::device_cache_key()
    }
    #[cfg(not(windows))]
    {
        "LOCAL".into()
    }
}
