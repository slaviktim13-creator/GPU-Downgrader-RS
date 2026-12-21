#[cfg(all(windows, not(target_arch = "x86_64")))]
compile_error!("dxgi-gpu-spoofer supports Windows x86_64 only.");

pub mod config;
pub mod dxgi_logic;
pub mod feature_downgrade;
pub mod logger;
pub mod vram_limiter;
#[cfg(windows)]
pub mod d3d12_hooks;
#[cfg(windows)]
pub mod dxgi_hooks;
#[cfg(windows)]
pub mod proxy;

#[cfg(windows)]
mod win_entry {
    use core::ffi::c_void;
    use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

    use windows::core::{BOOL, GUID, HRESULT};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::LibraryLoader::DisableThreadLibraryCalls;
    use windows::Win32::System::SystemServices::{DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH};

    use crate::proxy::{self, HR_E_FAIL, HR_E_NOTIMPL};

    static SELF_MODULE: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
    static SUMMARY_WRITTEN: AtomicBool = AtomicBool::new(false);

    pub(crate) fn current_module() -> HMODULE {
        HMODULE(SELF_MODULE.load(Ordering::Acquire))
    }

    #[no_mangle]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn DllMain(
        hinst_dll: HMODULE,
        fdw_reason: u32,
        _lpv_reserved: *mut c_void,
    ) -> BOOL {
        match fdw_reason {
            DLL_PROCESS_ATTACH => {
                // Record our HMODULE and bootstrap `gpu_spoof.ini` on first launch using
                // `OpenOptions::create_new(true)` (no overwrite, no LoadLibrary, no logger
                // mutex). `System32\dxgi.dll` and `gpu_spoof.log` still initialize lazily
                // on the first DXGI export call to stay safe under the OS loader lock.
                SELF_MODULE.store(hinst_dll.0, Ordering::Release);
                let _ = unsafe { DisableThreadLibraryCalls(hinst_dll) };
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = crate::config::ensure_default_config_file();
                }));
            }
            DLL_PROCESS_DETACH => {
                // Write the formatted session summary once using only lock-free atomics
                // and `Mutex::try_lock()` so teardown can never deadlock or block.
                // `System32\dxgi.dll` intentionally remains loaded until process exit.
                if !SUMMARY_WRITTEN.swap(true, Ordering::AcqRel) {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        crate::logger::emit_shutdown_summary();
                    }));
                }
            }
            _ => {}
        }
        BOOL(1)
    }

    #[no_mangle]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn CreateDXGIFactory(
        riid: *const GUID,
        pp_factory: *mut *mut c_void,
    ) -> HRESULT {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            crate::dxgi_hooks::create_dxgi_factory(riid, pp_factory)
        }))
        .unwrap_or(HR_E_FAIL)
    }

    #[no_mangle]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn CreateDXGIFactory1(
        riid: *const GUID,
        pp_factory: *mut *mut c_void,
    ) -> HRESULT {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            crate::dxgi_hooks::create_dxgi_factory1(riid, pp_factory)
        }))
        .unwrap_or(HR_E_FAIL)
    }

    #[no_mangle]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn CreateDXGIFactory2(
        flags: u32,
        riid: *const GUID,
        pp_factory: *mut *mut c_void,
    ) -> HRESULT {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            crate::dxgi_hooks::create_dxgi_factory2(flags, riid, pp_factory)
        }))
        .unwrap_or(HR_E_FAIL)
    }

    #[no_mangle]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn DXGIGetDebugInterface1(
        flags: u32,
        riid: *const GUID,
        pp_debug: *mut *mut c_void,
    ) -> HRESULT {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let Some(real) = proxy::get_real() else {
                return HR_E_FAIL;
            };
            let Some(func) = real.dxgi_get_debug_interface1 else {
                return HR_E_NOTIMPL;
            };
            crate::logger::debug(&format!("DXGIGetDebugInterface1(flags=0x{flags:X}) forwarded"));
            unsafe { func(flags, riid, pp_debug) }
        }))
        .unwrap_or(HR_E_FAIL)
    }
}

#[cfg(windows)]
pub(crate) use win_entry::current_module;
