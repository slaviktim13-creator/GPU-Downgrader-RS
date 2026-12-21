use core::ffi::c_void;
use core::sync::atomic::{AtomicPtr, Ordering};
use std::sync::OnceLock;

use windows::core::{GUID, HRESULT, PCSTR, PCWSTR};
use windows::Win32::Foundation::{FARPROC, HMODULE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;

// Standard Win32 HRESULT constants kept explicit so they do not drift across windows-rs versions.
pub(crate) const HR_E_NOTIMPL: HRESULT = HRESULT(0x8000_4001_u32 as i32);
pub(crate) const HR_E_FAIL: HRESULT = HRESULT(0x8000_4005_u32 as i32);

pub type FnCreateDXGIFactory =
    unsafe extern "system" fn(riid: *const GUID, pp_factory: *mut *mut c_void) -> HRESULT;
pub type FnCreateDXGIFactory1 =
    unsafe extern "system" fn(riid: *const GUID, pp_factory: *mut *mut c_void) -> HRESULT;
pub type FnCreateDXGIFactory2 = unsafe extern "system" fn(
    flags: u32,
    riid: *const GUID,
    pp_factory: *mut *mut c_void,
) -> HRESULT;
pub type FnDXGIGetDebugInterface1 = unsafe extern "system" fn(
    flags: u32,
    riid: *const GUID,
    pp_debug: *mut *mut c_void,
) -> HRESULT;

include!(concat!(env!("OUT_DIR"), "/generated_exports.rs"));

/// Safe fallback target when an optional export (such as Win11's
/// `DXGIDisableVBlankVirtualization`) is absent in System32\dxgi.dll.
unsafe extern "system" fn missing_export_e_notimpl() -> HRESULT {
    HR_E_NOTIMPL
}

/// Safe fallback target when System32\dxgi.dll itself could not be loaded.
unsafe extern "system" fn missing_library_e_fail() -> HRESULT {
    HR_E_FAIL
}

pub struct RealDxgi {
    _module: HMODULE,
    pub create_dxgi_factory: Option<FnCreateDXGIFactory>,
    pub create_dxgi_factory1: Option<FnCreateDXGIFactory1>,
    pub create_dxgi_factory2: Option<FnCreateDXGIFactory2>,
    pub dxgi_get_debug_interface1: Option<FnDXGIGetDebugInterface1>,
}

// Function pointers and module handles inside the loaded system dxgi.dll are
// immutable for the lifetime of the process once initialized.
unsafe impl Send for RealDxgi {}
unsafe impl Sync for RealDxgi {}

static REAL_DXGI: OnceLock<Option<RealDxgi>> = OnceLock::new();

fn build_system_dxgi_path() -> Vec<u16> {
    const SUFFIX: &str = "\\dxgi.dll\0";
    const FALLBACK: &str = "C:\\Windows\\System32\\dxgi.dll\0";

    let mut buf = vec![0u16; 260];
    loop {
        let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
        if len == 0 {
            return FALLBACK.encode_utf16().collect();
        }
        if len < buf.len() {
            buf.truncate(len);
            if buf.last() == Some(&(b'\\' as u16)) {
                buf.pop();
            }
            buf.extend(SUFFIX.encode_utf16());
            return buf;
        }
        if buf.len() >= 32_768 {
            return FALLBACK.encode_utf16().collect();
        }
        buf.resize(buf.len() * 2, 0);
    }
}

fn farproc_to_ptr(proc: FARPROC) -> *mut c_void {
    match proc {
        Some(f) => f as *const () as *mut c_void,
        None => core::ptr::null_mut(),
    }
}

unsafe fn resolve_typed<T: Copy>(module: HMODULE, name_cstr: &'static [u8]) -> Option<T> {
    debug_assert_eq!(core::mem::size_of::<T>(), core::mem::size_of::<usize>());
    let proc = unsafe { GetProcAddress(module, PCSTR(name_cstr.as_ptr())) }?;
    Some(unsafe { core::mem::transmute_copy::<unsafe extern "system" fn() -> isize, T>(&proc) })
}

fn init_real_dxgi() -> Option<RealDxgi> {
    // Load config eagerly outside DllMain loader lock on first DXGI call.
    let _ = crate::config::get_loaded();

    let path_utf16 = build_system_dxgi_path();
    let module = unsafe { LoadLibraryW(PCWSTR(path_utf16.as_ptr())) }.ok()?;

    // Guard against accidentally loading ourselves if DLL search redirection occurred.
    let self_module = crate::current_module();
    if !self_module.is_invalid() && module.0 == self_module.0 {
        return None;
    }

    for entry in PASSTHROUGH_EXPORTS {
        let raw = farproc_to_ptr(unsafe { GetProcAddress(module, PCSTR(entry.name_cstr.as_ptr())) });
        let target = if raw.is_null() {
            missing_export_e_notimpl as *const () as *mut c_void
        } else {
            raw
        };
        entry.slot.store(target, Ordering::Release);
    }

    let real = RealDxgi {
        _module: module,
        create_dxgi_factory: unsafe { resolve_typed(module, b"CreateDXGIFactory\0") },
        create_dxgi_factory1: unsafe { resolve_typed(module, b"CreateDXGIFactory1\0") },
        create_dxgi_factory2: unsafe { resolve_typed(module, b"CreateDXGIFactory2\0") },
        dxgi_get_debug_interface1: unsafe { resolve_typed(module, b"DXGIGetDebugInterface1\0") },
    };

    Some(real)
}

pub fn get_real() -> Option<&'static RealDxgi> {
    let real = REAL_DXGI.get_or_init(init_real_dxgi).as_ref();
    crate::logger::ensure_initialized();
    real
}

/// Cold-path initializer invoked from `dxgi_proxy_cold_init_and_dispatch` on the
/// first call to any passthrough export. Always returns a non-null callable pointer.
pub(crate) extern "system" fn proxy_init_and_load_slot(
    slot: *const AtomicPtr<c_void>,
) -> *const c_void {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let initialized = get_real().is_some();
        if !initialized {
            return missing_library_e_fail as *const () as *const c_void;
        }
        if slot.is_null() {
            return missing_library_e_fail as *const () as *const c_void;
        }
        let resolved = unsafe { (*slot).load(Ordering::Acquire) };
        if resolved.is_null() {
            missing_export_e_notimpl as *const () as *const c_void
        } else {
            resolved
        }
    }));

    match result {
        Ok(ptr) if !ptr.is_null() => ptr,
        _ => missing_library_e_fail as *const () as *const c_void,
    }
}
