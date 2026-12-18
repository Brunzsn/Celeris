//! Platform dynamic-library primitives (audited unsafe boundary).
//!
//! A library handle is never unloaded: the plugin registry keeps every opened
//! library alive for the whole process lifetime (SPEC 10.8).

use std::path::Path;

/// An opened dynamic library. The handle is never closed; dropping the value
/// intentionally leaks the OS handle so exported function pointers remain
/// valid (the registry also keeps an Arc alive for process lifetime).
pub(crate) struct Library {
    handle: *mut core::ffi::c_void,
    #[allow(dead_code)]
    path: std::path::PathBuf,
}

// The raw OS module handle is immutable after opening and only ever passed
// back to read-only symbol lookup APIs. Opening/symbol lookup are serialized
// by the registry lock; resident handles may be shared across isolate threads.
unsafe impl Send for Library {}
unsafe impl Sync for Library {}

impl Library {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        let handle = imp::open(path)?;
        Ok(Library { handle, path: path.to_path_buf() })
    }

    /// Look up a NUL-terminated symbol name. The returned pointer is a
    /// plugin function pointer valid while the library remains loaded.
    pub(crate) unsafe fn symbol(&self, name_with_nul: &[u8]) -> Result<*mut core::ffi::c_void, String> {
        unsafe { imp::symbol(self.handle, name_with_nul) }
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    type Hmodule = *mut core::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> Hmodule;
        fn GetProcAddress(h_module: Hmodule, lp_proc_name: *const u8) -> *mut core::ffi::c_void;
        fn GetLastError() -> u32;
    }

    pub(super) fn open(path: &Path) -> Result<Hmodule, String> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        // LoadLibraryW needs a NUL-terminated UTF-16 path.
        wide.push(0);
        let handle = unsafe { LoadLibraryW(wide.as_ptr()) };
        if handle.is_null() {
            let code = unsafe { GetLastError() };
            Err(format!("LoadLibraryW failed (Windows error {})", code))
        } else {
            Ok(handle)
        }
    }

    pub(super) unsafe fn symbol(
        handle: Hmodule,
        name_with_nul: &[u8],
    ) -> Result<*mut core::ffi::c_void, String> {
        if !name_with_nul.last().is_some_and(|b| *b == 0) {
            return Err("symbol name must be NUL-terminated".to_string());
        }
        let proc = unsafe { GetProcAddress(handle, name_with_nul.as_ptr()) };
        if proc.is_null() {
            let display = String::from_utf8_lossy(&name_with_nul[..name_with_nul.len().saturating_sub(1)]);
            Err(format!("symbol '{}' not found", display))
        } else {
            Ok(proc)
        }
    }

    // Silence unused import warning on some cfg combinations.
    #[allow(dead_code)]
    fn _assert_os_str(_: &OsStr) {}
}

#[cfg(unix)]
mod imp {
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    const RTLD_LOCAL: c_int = 4;
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    const RTLD_LOCAL: c_int = 0;
    const RTLD_NOW: c_int = 2;

    #[cfg_attr(
        all(unix, not(any(target_os = "macos", target_os = "ios"))),
        link(name = "dl")
    )]
    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlerror() -> *const c_char;
    }

    fn last_dl_error() -> String {
        let ptr = unsafe { dlerror() };
        if ptr.is_null() {
            "unknown dynamic loader error".to_string()
        } else {
            let text = unsafe { std::ffi::CStr::from_ptr(ptr) };
            text.to_string_lossy().into_owned()
        }
    }

    pub(super) fn open(path: &Path) -> Result<*mut c_void, String> {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| "library path contains NUL byte".to_string())?;
        // Clear any stale loader error before calling dlopen.
        let _ = unsafe { dlerror() };
        let handle = unsafe { dlopen(c_path.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
        if handle.is_null() {
            Err(last_dl_error())
        } else {
            Ok(handle)
        }
    }

    pub(super) unsafe fn symbol(
        handle: *mut c_void,
        name_with_nul: &[u8],
    ) -> Result<*mut c_void, String> {
        if !name_with_nul.last().is_some_and(|b| *b == 0) {
            return Err("symbol name must be NUL-terminated".to_string());
        }
        // Clear stale errors so a NULL result is attributable to this lookup.
        let _ = unsafe { dlerror() };
        let sym = unsafe { dlsym(handle, name_with_nul.as_ptr() as *const c_char) };
        if sym.is_null() {
            let display = String::from_utf8_lossy(&name_with_nul[..name_with_nul.len().saturating_sub(1)]);
            Err(format!("symbol '{}' not found: {}", display, last_dl_error()))
        } else {
            Ok(sym)
        }
    }
}

#[cfg(not(any(windows, unix)))]
compile_error!("levitas-plugin-loader supports Windows and Unix-like dynamic loaders");
