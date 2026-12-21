//! Manual `#[repr(C)]` COM vtable wrappers for `IDXGIFactory`..`IDXGIFactory7`
//! and `IDXGIAdapter`..`IDXGIAdapter4`.
//!
//! Manual vtables are used instead of `#[implement(...)]` so that `QueryInterface`
//! can cleanly forward undocumented Microsoft private/internal COM IIDs (requested
//! by `D3D12CreateDevice` and `D3D11CreateDevice`) to the underlying real DXGI object
//! without failing with `E_NOINTERFACE`, while still enforcing exact interface support
//! bounds for public DXGI interfaces.

use core::ffi::c_void;
use core::mem::ManuallyDrop;
use core::sync::atomic::{fence, AtomicU32, Ordering};
use std::collections::HashSet;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Mutex, OnceLock};

use windows::core::{BOOL, GUID, HRESULT, IUnknown, Interface};
use windows::Win32::Foundation::{
    E_NOINTERFACE, E_POINTER, HANDLE, HMODULE, HWND, LUID, S_OK,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ADAPTER_DESC, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_DESC2, DXGI_ADAPTER_DESC3,
    DXGI_CREATE_FACTORY_FLAGS, DXGI_FEATURE, DXGI_GPU_PREFERENCE,
    DXGI_MEMORY_SEGMENT_GROUP, DXGI_MWA_FLAGS, DXGI_QUERY_VIDEO_MEMORY_INFO,
    DXGI_SWAP_CHAIN_DESC, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FULLSCREEN_DESC,
    IDXGIAdapter, IDXGIAdapter1, IDXGIAdapter2, IDXGIAdapter3, IDXGIAdapter4,
    IDXGIAdapter4_Vtbl, IDXGIAdapter3_Vtbl, IDXGIAdapter2_Vtbl, IDXGIAdapter1_Vtbl,
    IDXGIAdapter_Vtbl, IDXGIFactory, IDXGIFactory1, IDXGIFactory1_Vtbl, IDXGIFactory2,
    IDXGIFactory2_Vtbl, IDXGIFactory3, IDXGIFactory3_Vtbl, IDXGIFactory4,
    IDXGIFactory4_Vtbl, IDXGIFactory5, IDXGIFactory5_Vtbl, IDXGIFactory6,
    IDXGIFactory6_Vtbl, IDXGIFactory7, IDXGIFactory7_Vtbl, IDXGIFactory_Vtbl,
    IDXGIObject, IDXGIObject_Vtbl,
};

use crate::config;
use crate::dxgi_logic::{
    apply_adapter_passport, apply_vram_budget_clamp, format_utf16_z, is_nvidia_discrete,
    AdapterDescMutation,
};
use crate::logger;
use crate::proxy::{self, HR_E_FAIL, HR_E_NOTIMPL};

const MIB: u64 = 1024 * 1024;

fn is_factory_iid(iid: &GUID) -> bool {
    *iid == IDXGIFactory::IID
        || *iid == IDXGIFactory1::IID
        || *iid == IDXGIFactory2::IID
        || *iid == IDXGIFactory3::IID
        || *iid == IDXGIFactory4::IID
        || *iid == IDXGIFactory5::IID
        || *iid == IDXGIFactory6::IID
        || *iid == IDXGIFactory7::IID
}

fn is_adapter_iid(iid: &GUID) -> bool {
    *iid == IDXGIAdapter::IID
        || *iid == IDXGIAdapter1::IID
        || *iid == IDXGIAdapter2::IID
        || *iid == IDXGIAdapter3::IID
        || *iid == IDXGIAdapter4::IID
}

fn gpu_pref_name(pref: DXGI_GPU_PREFERENCE) -> &'static str {
    match pref.0 {
        0 => "UNSPECIFIED",
        1 => "MINIMUM_POWER",
        2 => "HIGH_PERFORMANCE",
        _ => "UNKNOWN",
    }
}

fn log_adapter_passport(
    method: &str,
    original_desc: &str,
    reported_desc: &str,
    mutation: &AdapterDescMutation,
) {
    let orig_mib = mutation.original.dedicated_video_memory as u64 / MIB;
    let rep_mib = mutation.reported.dedicated_video_memory as u64 / MIB;
    if mutation.spoofed {
        logger::info(&format!(
            "{method}: spoofed \"{original_desc}\" (0x{:04X}:0x{:04X}, {} MiB) -> \"{reported_desc}\" (VendorId=0x{:04X}, DeviceId=0x{:04X}, SubSysId=0x{:08X}, Rev=0x{:02X}, DedicatedVideoMemory={} MiB [{} bytes])",
            mutation.original.vendor_id,
            mutation.original.device_id,
            orig_mib,
            mutation.reported.vendor_id,
            mutation.reported.device_id,
            mutation.reported.sub_sys_id,
            mutation.reported.revision,
            rep_mib,
            mutation.reported.dedicated_video_memory,
        ));
    } else {
        logger::info(&format!(
            "{method}: passthrough \"{reported_desc}\" (VendorId=0x{:04X}, DeviceId=0x{:04X}, DedicatedVideoMemory={} MiB [{} bytes])",
            mutation.reported.vendor_id,
            mutation.reported.device_id,
            rep_mib,
            mutation.reported.dedicated_video_memory,
        ));
    }
}

// ============================================================================
// Live SpoofedDxgiAdapter registry (for safe unwrapping in D3D12CreateDevice)
// ============================================================================

static LIVE_ADAPTERS: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();

fn live_adapters() -> &'static Mutex<HashSet<usize>> {
    LIVE_ADAPTERS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn register_live_adapter(ptr: *mut SpoofedDxgiAdapter) {
    let mut set = live_adapters().lock().unwrap_or_else(|e| e.into_inner());
    set.insert(ptr as usize);
}

fn unregister_live_adapter(ptr: *mut SpoofedDxgiAdapter) {
    let mut set = live_adapters().lock().unwrap_or_else(|e| e.into_inner());
    set.remove(&(ptr as usize));
}

/// If `ptr` is a live `SpoofedDxgiAdapter` created by this proxy, returns the
/// underlying real `IUnknown*` / `IDXGIAdapter*` pointer without altering its
/// reference count. Returns `None` for any foreign/unwrapped pointer without
/// dereferencing it.
pub(crate) fn unwrap_adapter_raw(ptr: *mut c_void) -> Option<*mut c_void> {
    if ptr.is_null() {
        return None;
    }
    let set = live_adapters().lock().unwrap_or_else(|e| e.into_inner());
    if !set.contains(&(ptr as usize)) {
        return None;
    }
    let obj = unsafe { adapter_ref(ptr) };
    Some(obj.unknown.as_raw())
}

// ============================================================================
// QueryVideoMemoryInfo integration with vram_limiter
// ============================================================================

/// Hook invoked by `SpoofedDxgiAdapter::QueryVideoMemoryInfo` for local VRAM queries.
/// Replaces `Budget` with the active profile's emulated limit and `CurrentUsage`
/// with the live tracked D3D12 allocation sum from `vram_limiter`.
fn on_query_video_memory_info(
    node_index: u32,
    segment_group: DXGI_MEMORY_SEGMENT_GROUP,
    info: &mut DXGI_QUERY_VIDEO_MEMORY_INFO,
) {
    let cfg = config::get();
    if !cfg.emulation.enabled || !cfg.emulation.enforce_vram_budget {
        return;
    }

    let orig_budget = info.Budget;
    let orig_usage = info.CurrentUsage;
    let orig_avail = info.AvailableForReservation;

    let snap = crate::vram_limiter::snapshot();
    let clamped = apply_vram_budget_clamp(
        segment_group.0,
        &mut info.Budget,
        &mut info.CurrentUsage,
        &mut info.AvailableForReservation,
        snap.current_allocated_bytes,
        &cfg.profile,
    );

    if clamped {
        logger::debug(&format!(
            "QueryVideoMemoryInfo(node={node_index}, LOCAL): Budget {}->{} MiB, Usage {}->{} MiB (peak={} MiB, ooms={}, slow={}), AvailForRes {}->{} MiB",
            orig_budget / MIB,
            info.Budget / MIB,
            orig_usage / MIB,
            info.CurrentUsage / MIB,
            snap.peak_allocated_bytes / MIB,
            snap.oom_rejections,
            snap.in_slow_segment,
            orig_avail / MIB,
            info.AvailableForReservation / MIB,
        ));
    }
}

// ============================================================================
// SpoofedDxgiAdapter (IDXGIAdapter .. IDXGIAdapter4)
// ============================================================================

#[repr(C)]
struct SpoofedDxgiAdapter {
    vtbl: *const IDXGIAdapter4_Vtbl,
    ref_count: AtomicU32,
    unknown: IUnknown,
    a0: IDXGIAdapter,
    a1: Option<IDXGIAdapter1>,
    a2: Option<IDXGIAdapter2>,
    a3: Option<IDXGIAdapter3>,
    a4: Option<IDXGIAdapter4>,
}

impl SpoofedDxgiAdapter {
    fn supports_iid(&self, iid: &GUID) -> bool {
        if *iid == IUnknown::IID || *iid == IDXGIObject::IID || *iid == IDXGIAdapter::IID {
            return true;
        }
        if *iid == IDXGIAdapter1::IID {
            return self.a1.is_some();
        }
        if *iid == IDXGIAdapter2::IID {
            return self.a2.is_some();
        }
        if *iid == IDXGIAdapter3::IID {
            return self.a3.is_some();
        }
        if *iid == IDXGIAdapter4::IID {
            return self.a4.is_some();
        }
        false
    }

    /// Inspects an owned raw adapter pointer and wraps it in `SpoofedDxgiAdapter`
    /// if it is a discrete NVIDIA GPU (`VendorId == 0x10DE`, non-software) and the
    /// requested `riid` is a public adapter interface supported by the inner object.
    ///
    /// Preserves COM reference-count balance on every path (always returns an owned ref).
    unsafe fn maybe_wrap_owned(
        source: &str,
        raw: *mut c_void,
        riid: &GUID,
    ) -> *mut c_void {
        if raw.is_null() {
            return raw;
        }
        if *riid != IUnknown::IID && *riid != IDXGIObject::IID && !is_adapter_iid(riid) {
            return raw;
        }

        let unk = ManuallyDrop::new(unsafe { IUnknown::from_raw(raw) });

        // Inspect real adapter descriptor without invoking our own wrapper hooks.
        let (vendor_id, flags, real_name, real_device_id) =
            if let Ok(a1) = unk.cast::<IDXGIAdapter1>() {
                match unsafe { a1.GetDesc1() } {
                    Ok(d) => (d.VendorId, d.Flags, format_utf16_z(&d.Description), d.DeviceId),
                    Err(_) => return raw,
                }
            } else if let Ok(a0) = unk.cast::<IDXGIAdapter>() {
                match unsafe { a0.GetDesc() } {
                    Ok(d) => (d.VendorId, 0u32, format_utf16_z(&d.Description), d.DeviceId),
                    Err(_) => return raw,
                }
            } else {
                return raw;
            };

        if !is_nvidia_discrete(vendor_id, flags) {
            logger::debug(&format!(
                "{source}: leaving non-target adapter \"{real_name}\" (VendorId=0x{vendor_id:04X}, DeviceId=0x{real_device_id:04X}, Flags=0x{flags:X}) unwrapped"
            ));
            return raw;
        }

        let Ok(a0) = unk.cast::<IDXGIAdapter>() else {
            return raw;
        };

        let wrapper = Self {
            vtbl: &ADAPTER_VTBL,
            ref_count: AtomicU32::new(1),
            unknown: ManuallyDrop::into_inner(unk),
            a1: a0.cast::<IDXGIAdapter1>().ok(),
            a2: a0.cast::<IDXGIAdapter2>().ok(),
            a3: a0.cast::<IDXGIAdapter3>().ok(),
            a4: a0.cast::<IDXGIAdapter4>().ok(),
            a0,
        };

        if !wrapper.supports_iid(riid) {
            // Unwind cleanly without leaking or dropping the caller's original ref:
            // rebuild raw pointer from `wrapper.unknown` via `into_raw`.
            let Self {
                unknown,
                a0,
                a1,
                a2,
                a3,
                a4,
                ..
            } = wrapper;
            drop(a4);
            drop(a3);
            drop(a2);
            drop(a1);
            drop(a0);
            return unknown.into_raw();
        }

        logger::info(&format!(
            "{source}: wrapped NVIDIA adapter \"{real_name}\" (0x{vendor_id:04X}:0x{real_device_id:04X}) -> SpoofedDxgiAdapter"
        ));
        crate::d3d12_hooks::ensure_hooks_installed();
        let boxed = Box::into_raw(Box::new(wrapper));
        register_live_adapter(boxed);
        boxed as *mut c_void
    }
}

unsafe fn adapter_ref<'a>(this: *mut c_void) -> &'a SpoofedDxgiAdapter {
    unsafe { &*(this as *const SpoofedDxgiAdapter) }
}

unsafe extern "system" fn adapter_query_interface(
    this: *mut c_void,
    iid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = core::ptr::null_mut() };
    if this.is_null() || iid.is_null() {
        return E_POINTER;
    }

    catch_unwind(AssertUnwindSafe(|| {
        let obj = unsafe { adapter_ref(this) };
        let req = unsafe { *iid };

        if req == IUnknown::IID || req == IDXGIObject::IID || is_adapter_iid(&req) {
            if obj.supports_iid(&req) {
                unsafe { adapter_add_ref(this) };
                unsafe { *ppv = this };
                return S_OK;
            }
            return E_NOINTERFACE;
        }

        // Forward unknown / internal Microsoft IIDs (e.g. D3D12 runtime private interfaces).
        unsafe { (obj.unknown.vtable().QueryInterface)(obj.unknown.as_raw(), iid, ppv) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn adapter_add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let obj = unsafe { adapter_ref(this) };
    obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn adapter_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let obj = unsafe { adapter_ref(this) };
    let prev = obj.ref_count.fetch_sub(1, Ordering::Release);
    if prev == 1 {
        fence(Ordering::Acquire);
        let typed = this as *mut SpoofedDxgiAdapter;
        unregister_live_adapter(typed);
        unsafe { drop(Box::from_raw(typed)) };
    }
    prev - 1
}

unsafe extern "system" fn adapter_set_private_data(
    this: *mut c_void,
    name: *const GUID,
    data_size: u32,
    p_data: *const c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let a0 = &unsafe { adapter_ref(this) }.a0;
        unsafe { (a0.vtable().base__.SetPrivateData)(a0.as_raw(), name, data_size, p_data) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn adapter_set_private_data_interface(
    this: *mut c_void,
    name: *const GUID,
    p_unknown: *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let a0 = &unsafe { adapter_ref(this) }.a0;
        unsafe {
            (a0.vtable().base__.SetPrivateDataInterface)(a0.as_raw(), name, p_unknown)
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn adapter_get_private_data(
    this: *mut c_void,
    name: *const GUID,
    p_data_size: *mut u32,
    p_data: *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let a0 = &unsafe { adapter_ref(this) }.a0;
        unsafe { (a0.vtable().base__.GetPrivateData)(a0.as_raw(), name, p_data_size, p_data) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn adapter_get_parent(
    this: *mut c_void,
    riid: *const GUID,
    pp_parent: *mut *mut c_void,
) -> HRESULT {
    if pp_parent.is_null() {
        return E_POINTER;
    }
    unsafe { *pp_parent = core::ptr::null_mut() };
    if this.is_null() || riid.is_null() {
        return E_POINTER;
    }

    catch_unwind(AssertUnwindSafe(|| {
        let a0 = &unsafe { adapter_ref(this) }.a0;
        let mut raw = core::ptr::null_mut();
        let hr = unsafe { (a0.vtable().base__.GetParent)(a0.as_raw(), riid, &mut raw) };
        if hr.is_err() || raw.is_null() {
            return hr;
        }
        let req = unsafe { *riid };
        if config::get().emulation.enabled && is_factory_iid(&req) {
            unsafe { *pp_parent = SpoofedDxgiFactory::maybe_wrap_owned("Adapter::GetParent", raw, &req) };
        } else {
            unsafe { *pp_parent = raw };
        }
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn adapter_enum_outputs(
    this: *mut c_void,
    output: u32,
    pp_output: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let a0 = &unsafe { adapter_ref(this) }.a0;
        unsafe { (a0.vtable().EnumOutputs)(a0.as_raw(), output, pp_output) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn adapter_get_desc(
    this: *mut c_void,
    p_desc: *mut DXGI_ADAPTER_DESC,
) -> HRESULT {
    if this.is_null() || p_desc.is_null() {
        return E_POINTER;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let a0 = &unsafe { adapter_ref(this) }.a0;
        let hr = unsafe { (a0.vtable().GetDesc)(a0.as_raw(), p_desc) };
        if hr.is_err() {
            return hr;
        }

        let cfg = config::get();
        let desc = unsafe { &mut *p_desc };
        let orig_name = format_utf16_z(&desc.Description);
        let apply = cfg.emulation.enabled && cfg.emulation.spoof_adapter_desc;
        let mutation = apply_adapter_passport(
            &mut desc.Description,
            &mut desc.VendorId,
            &mut desc.DeviceId,
            &mut desc.SubSysId,
            &mut desc.Revision,
            &mut desc.DedicatedVideoMemory,
            &cfg.profile,
            apply,
        );
        let rep_name = format_utf16_z(&desc.Description);
        log_adapter_passport("IDXGIAdapter::GetDesc", &orig_name, &rep_name, &mutation);
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn adapter_check_interface_support(
    this: *mut c_void,
    interface_name: *const GUID,
    p_umd_version: *mut i64,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let a0 = &unsafe { adapter_ref(this) }.a0;
        unsafe { (a0.vtable().CheckInterfaceSupport)(a0.as_raw(), interface_name, p_umd_version) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn adapter_get_desc1(
    this: *mut c_void,
    p_desc: *mut DXGI_ADAPTER_DESC1,
) -> HRESULT {
    if this.is_null() || p_desc.is_null() {
        return E_POINTER;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref a1) = unsafe { adapter_ref(this) }.a1 else {
            return E_NOINTERFACE;
        };
        let hr = unsafe { (a1.vtable().GetDesc1)(a1.as_raw(), p_desc) };
        if hr.is_err() {
            return hr;
        }

        let cfg = config::get();
        let desc = unsafe { &mut *p_desc };
        let orig_name = format_utf16_z(&desc.Description);
        let apply = cfg.emulation.enabled && cfg.emulation.spoof_adapter_desc;
        let mutation = apply_adapter_passport(
            &mut desc.Description,
            &mut desc.VendorId,
            &mut desc.DeviceId,
            &mut desc.SubSysId,
            &mut desc.Revision,
            &mut desc.DedicatedVideoMemory,
            &cfg.profile,
            apply,
        );
        let rep_name = format_utf16_z(&desc.Description);
        log_adapter_passport("IDXGIAdapter1::GetDesc1", &orig_name, &rep_name, &mutation);
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn adapter_get_desc2(
    this: *mut c_void,
    p_desc: *mut DXGI_ADAPTER_DESC2,
) -> HRESULT {
    if this.is_null() || p_desc.is_null() {
        return E_POINTER;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref a2) = unsafe { adapter_ref(this) }.a2 else {
            return E_NOINTERFACE;
        };
        let hr = unsafe { (a2.vtable().GetDesc2)(a2.as_raw(), p_desc) };
        if hr.is_err() {
            return hr;
        }

        let cfg = config::get();
        let desc = unsafe { &mut *p_desc };
        let orig_name = format_utf16_z(&desc.Description);
        let apply = cfg.emulation.enabled && cfg.emulation.spoof_adapter_desc;
        let mutation = apply_adapter_passport(
            &mut desc.Description,
            &mut desc.VendorId,
            &mut desc.DeviceId,
            &mut desc.SubSysId,
            &mut desc.Revision,
            &mut desc.DedicatedVideoMemory,
            &cfg.profile,
            apply,
        );
        let rep_name = format_utf16_z(&desc.Description);
        log_adapter_passport("IDXGIAdapter2::GetDesc2", &orig_name, &rep_name, &mutation);
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn adapter_reg_hw_content_protection(
    this: *mut c_void,
    h_event: HANDLE,
    p_dw_cookie: *mut u32,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref a3) = unsafe { adapter_ref(this) }.a3 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (a3.vtable().RegisterHardwareContentProtectionTeardownStatusEvent)(
                a3.as_raw(),
                h_event,
                p_dw_cookie,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn adapter_unreg_hw_content_protection(this: *mut c_void, cookie: u32) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(ref a3) = unsafe { adapter_ref(this) }.a3 {
            unsafe {
                (a3.vtable().UnregisterHardwareContentProtectionTeardownStatus)(
                    a3.as_raw(),
                    cookie,
                )
            };
        }
    }));
}

unsafe extern "system" fn adapter_query_video_memory_info(
    this: *mut c_void,
    node_index: u32,
    memory_segment_group: DXGI_MEMORY_SEGMENT_GROUP,
    p_video_memory_info: *mut DXGI_QUERY_VIDEO_MEMORY_INFO,
) -> HRESULT {
    if this.is_null() || p_video_memory_info.is_null() {
        return E_POINTER;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref a3) = unsafe { adapter_ref(this) }.a3 else {
            return E_NOINTERFACE;
        };
        let hr = unsafe {
            (a3.vtable().QueryVideoMemoryInfo)(
                a3.as_raw(),
                node_index,
                memory_segment_group,
                p_video_memory_info,
            )
        };
        if hr.is_ok() {
            on_query_video_memory_info(node_index, memory_segment_group, unsafe {
                &mut *p_video_memory_info
            });
        }
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn adapter_set_video_memory_reservation(
    this: *mut c_void,
    node_index: u32,
    memory_segment_group: DXGI_MEMORY_SEGMENT_GROUP,
    reservation: u64,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref a3) = unsafe { adapter_ref(this) }.a3 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (a3.vtable().SetVideoMemoryReservation)(
                a3.as_raw(),
                node_index,
                memory_segment_group,
                reservation,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn adapter_reg_budget_change_event(
    this: *mut c_void,
    h_event: HANDLE,
    p_dw_cookie: *mut u32,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref a3) = unsafe { adapter_ref(this) }.a3 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (a3.vtable().RegisterVideoMemoryBudgetChangeNotificationEvent)(
                a3.as_raw(),
                h_event,
                p_dw_cookie,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn adapter_unreg_budget_change_event(this: *mut c_void, cookie: u32) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(ref a3) = unsafe { adapter_ref(this) }.a3 {
            unsafe {
                (a3.vtable().UnregisterVideoMemoryBudgetChangeNotification)(a3.as_raw(), cookie)
            };
        }
    }));
}

unsafe extern "system" fn adapter_get_desc3(
    this: *mut c_void,
    p_desc: *mut DXGI_ADAPTER_DESC3,
) -> HRESULT {
    if this.is_null() || p_desc.is_null() {
        return E_POINTER;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref a4) = unsafe { adapter_ref(this) }.a4 else {
            return E_NOINTERFACE;
        };
        let hr = unsafe { (a4.vtable().GetDesc3)(a4.as_raw(), p_desc) };
        if hr.is_err() {
            return hr;
        }

        let cfg = config::get();
        let desc = unsafe { &mut *p_desc };
        let orig_name = format_utf16_z(&desc.Description);
        let apply = cfg.emulation.enabled && cfg.emulation.spoof_adapter_desc;
        let mutation = apply_adapter_passport(
            &mut desc.Description,
            &mut desc.VendorId,
            &mut desc.DeviceId,
            &mut desc.SubSysId,
            &mut desc.Revision,
            &mut desc.DedicatedVideoMemory,
            &cfg.profile,
            apply,
        );
        let rep_name = format_utf16_z(&desc.Description);
        log_adapter_passport("IDXGIAdapter4::GetDesc3", &orig_name, &rep_name, &mutation);
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

static ADAPTER_VTBL: IDXGIAdapter4_Vtbl = IDXGIAdapter4_Vtbl {
    base__: IDXGIAdapter3_Vtbl {
        base__: IDXGIAdapter2_Vtbl {
            base__: IDXGIAdapter1_Vtbl {
                base__: IDXGIAdapter_Vtbl {
                    base__: IDXGIObject_Vtbl {
                        base__: windows::core::IUnknown_Vtbl {
                            QueryInterface: adapter_query_interface,
                            AddRef: adapter_add_ref,
                            Release: adapter_release,
                        },
                        SetPrivateData: adapter_set_private_data,
                        SetPrivateDataInterface: adapter_set_private_data_interface,
                        GetPrivateData: adapter_get_private_data,
                        GetParent: adapter_get_parent,
                    },
                    EnumOutputs: adapter_enum_outputs,
                    GetDesc: adapter_get_desc,
                    CheckInterfaceSupport: adapter_check_interface_support,
                },
                GetDesc1: adapter_get_desc1,
            },
            GetDesc2: adapter_get_desc2,
        },
        RegisterHardwareContentProtectionTeardownStatusEvent: adapter_reg_hw_content_protection,
        UnregisterHardwareContentProtectionTeardownStatus: adapter_unreg_hw_content_protection,
        QueryVideoMemoryInfo: adapter_query_video_memory_info,
        SetVideoMemoryReservation: adapter_set_video_memory_reservation,
        RegisterVideoMemoryBudgetChangeNotificationEvent: adapter_reg_budget_change_event,
        UnregisterVideoMemoryBudgetChangeNotification: adapter_unreg_budget_change_event,
    },
    GetDesc3: adapter_get_desc3,
};

// ============================================================================
// SpoofedDxgiFactory (IDXGIFactory .. IDXGIFactory7)
// ============================================================================

#[repr(C)]
struct SpoofedDxgiFactory {
    vtbl: *const IDXGIFactory7_Vtbl,
    ref_count: AtomicU32,
    unknown: IUnknown,
    f0: IDXGIFactory,
    f1: Option<IDXGIFactory1>,
    f2: Option<IDXGIFactory2>,
    f3: Option<IDXGIFactory3>,
    f4: Option<IDXGIFactory4>,
    f5: Option<IDXGIFactory5>,
    f6: Option<IDXGIFactory6>,
    f7: Option<IDXGIFactory7>,
}

impl SpoofedDxgiFactory {
    fn supports_iid(&self, iid: &GUID) -> bool {
        if *iid == IUnknown::IID || *iid == IDXGIObject::IID || *iid == IDXGIFactory::IID {
            return true;
        }
        if *iid == IDXGIFactory1::IID {
            return self.f1.is_some();
        }
        if *iid == IDXGIFactory2::IID {
            return self.f2.is_some();
        }
        if *iid == IDXGIFactory3::IID {
            return self.f3.is_some();
        }
        if *iid == IDXGIFactory4::IID {
            return self.f4.is_some();
        }
        if *iid == IDXGIFactory5::IID {
            return self.f5.is_some();
        }
        if *iid == IDXGIFactory6::IID {
            return self.f6.is_some();
        }
        if *iid == IDXGIFactory7::IID {
            return self.f7.is_some();
        }
        false
    }

    fn highest_version(&self) -> u8 {
        if self.f7.is_some() {
            7
        } else if self.f6.is_some() {
            6
        } else if self.f5.is_some() {
            5
        } else if self.f4.is_some() {
            4
        } else if self.f3.is_some() {
            3
        } else if self.f2.is_some() {
            2
        } else if self.f1.is_some() {
            1
        } else {
            0
        }
    }

    /// Consumes an owned raw factory pointer and wraps it in `SpoofedDxgiFactory` if
    /// `riid` is a supported public factory interface. Preserves refcount balance.
    unsafe fn maybe_wrap_owned(
        source: &str,
        raw: *mut c_void,
        riid: &GUID,
    ) -> *mut c_void {
        if raw.is_null() {
            return raw;
        }
        if *riid != IUnknown::IID && *riid != IDXGIObject::IID && !is_factory_iid(riid) {
            return raw;
        }

        let unk = ManuallyDrop::new(unsafe { IUnknown::from_raw(raw) });
        let Ok(f0) = unk.cast::<IDXGIFactory>() else {
            return raw;
        };

        let wrapper = Self {
            vtbl: &FACTORY_VTBL,
            ref_count: AtomicU32::new(1),
            unknown: ManuallyDrop::into_inner(unk),
            f1: f0.cast::<IDXGIFactory1>().ok(),
            f2: f0.cast::<IDXGIFactory2>().ok(),
            f3: f0.cast::<IDXGIFactory3>().ok(),
            f4: f0.cast::<IDXGIFactory4>().ok(),
            f5: f0.cast::<IDXGIFactory5>().ok(),
            f6: f0.cast::<IDXGIFactory6>().ok(),
            f7: f0.cast::<IDXGIFactory7>().ok(),
            f0,
        };

        if !wrapper.supports_iid(riid) {
            let Self {
                unknown,
                f0,
                f1,
                f2,
                f3,
                f4,
                f5,
                f6,
                f7,
                ..
            } = wrapper;
            drop(f7);
            drop(f6);
            drop(f5);
            drop(f4);
            drop(f3);
            drop(f2);
            drop(f1);
            drop(f0);
            return unknown.into_raw();
        }

        logger::info(&format!(
            "{source}: wrapped factory (up to IDXGIFactory{}) -> SpoofedDxgiFactory",
            wrapper.highest_version()
        ));
        Box::into_raw(Box::new(wrapper)) as *mut c_void
    }
}

unsafe fn factory_ref<'a>(this: *mut c_void) -> &'a SpoofedDxgiFactory {
    unsafe { &*(this as *const SpoofedDxgiFactory) }
}

unsafe extern "system" fn factory_query_interface(
    this: *mut c_void,
    iid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = core::ptr::null_mut() };
    if this.is_null() || iid.is_null() {
        return E_POINTER;
    }

    catch_unwind(AssertUnwindSafe(|| {
        let obj = unsafe { factory_ref(this) };
        let req = unsafe { *iid };

        if req == IUnknown::IID || req == IDXGIObject::IID || is_factory_iid(&req) {
            if obj.supports_iid(&req) {
                unsafe { factory_add_ref(this) };
                unsafe { *ppv = this };
                return S_OK;
            }
            return E_NOINTERFACE;
        }

        // Forward unknown / internal Microsoft IIDs to the real factory object.
        unsafe { (obj.unknown.vtable().QueryInterface)(obj.unknown.as_raw(), iid, ppv) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let obj = unsafe { factory_ref(this) };
    obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn factory_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let obj = unsafe { factory_ref(this) };
    let prev = obj.ref_count.fetch_sub(1, Ordering::Release);
    if prev == 1 {
        fence(Ordering::Acquire);
        unsafe { drop(Box::from_raw(this as *mut SpoofedDxgiFactory)) };
    }
    prev - 1
}

unsafe extern "system" fn factory_set_private_data(
    this: *mut c_void,
    name: *const GUID,
    data_size: u32,
    p_data: *const c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let f0 = &unsafe { factory_ref(this) }.f0;
        unsafe { (f0.vtable().base__.SetPrivateData)(f0.as_raw(), name, data_size, p_data) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_set_private_data_interface(
    this: *mut c_void,
    name: *const GUID,
    p_unknown: *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let f0 = &unsafe { factory_ref(this) }.f0;
        unsafe {
            (f0.vtable().base__.SetPrivateDataInterface)(f0.as_raw(), name, p_unknown)
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_get_private_data(
    this: *mut c_void,
    name: *const GUID,
    p_data_size: *mut u32,
    p_data: *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let f0 = &unsafe { factory_ref(this) }.f0;
        unsafe { (f0.vtable().base__.GetPrivateData)(f0.as_raw(), name, p_data_size, p_data) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_get_parent(
    this: *mut c_void,
    riid: *const GUID,
    pp_parent: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let f0 = &unsafe { factory_ref(this) }.f0;
        unsafe { (f0.vtable().base__.GetParent)(f0.as_raw(), riid, pp_parent) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_enum_adapters(
    this: *mut c_void,
    adapter_index: u32,
    pp_adapter: *mut *mut c_void,
) -> HRESULT {
    if pp_adapter.is_null() {
        return E_POINTER;
    }
    unsafe { *pp_adapter = core::ptr::null_mut() };
    if this.is_null() {
        return E_POINTER;
    }

    catch_unwind(AssertUnwindSafe(|| {
        let f0 = &unsafe { factory_ref(this) }.f0;
        let mut raw = core::ptr::null_mut();
        let hr = unsafe { (f0.vtable().EnumAdapters)(f0.as_raw(), adapter_index, &mut raw) };
        if hr.is_err() || raw.is_null() {
            return hr;
        }
        let label = format!("IDXGIFactory::EnumAdapters({adapter_index})");
        unsafe { *pp_adapter = SpoofedDxgiAdapter::maybe_wrap_owned(&label, raw, &IDXGIAdapter::IID) };
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_make_window_association(
    this: *mut c_void,
    window_handle: HWND,
    flags: DXGI_MWA_FLAGS,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let f0 = &unsafe { factory_ref(this) }.f0;
        unsafe { (f0.vtable().MakeWindowAssociation)(f0.as_raw(), window_handle, flags) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_get_window_association(
    this: *mut c_void,
    p_window_handle: *mut HWND,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let f0 = &unsafe { factory_ref(this) }.f0;
        unsafe { (f0.vtable().GetWindowAssociation)(f0.as_raw(), p_window_handle) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_create_swap_chain(
    this: *mut c_void,
    p_device: *mut c_void,
    p_desc: *const DXGI_SWAP_CHAIN_DESC,
    pp_swap_chain: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let f0 = &unsafe { factory_ref(this) }.f0;
        unsafe { (f0.vtable().CreateSwapChain)(f0.as_raw(), p_device, p_desc, pp_swap_chain) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_create_software_adapter(
    this: *mut c_void,
    module: HMODULE,
    pp_adapter: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let f0 = &unsafe { factory_ref(this) }.f0;
        unsafe { (f0.vtable().CreateSoftwareAdapter)(f0.as_raw(), module, pp_adapter) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_enum_adapters1(
    this: *mut c_void,
    adapter_index: u32,
    pp_adapter: *mut *mut c_void,
) -> HRESULT {
    if pp_adapter.is_null() {
        return E_POINTER;
    }
    unsafe { *pp_adapter = core::ptr::null_mut() };
    if this.is_null() {
        return E_POINTER;
    }

    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f1) = unsafe { factory_ref(this) }.f1 else {
            return E_NOINTERFACE;
        };
        let mut raw = core::ptr::null_mut();
        let hr = unsafe { (f1.vtable().EnumAdapters1)(f1.as_raw(), adapter_index, &mut raw) };
        if hr.is_err() || raw.is_null() {
            return hr;
        }
        let label = format!("IDXGIFactory1::EnumAdapters1({adapter_index})");
        unsafe {
            *pp_adapter = SpoofedDxgiAdapter::maybe_wrap_owned(&label, raw, &IDXGIAdapter1::IID)
        };
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_is_current(this: *mut c_void) -> BOOL {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f1) = unsafe { factory_ref(this) }.f1 else {
            return BOOL(0);
        };
        unsafe { (f1.vtable().IsCurrent)(f1.as_raw()) }
    }))
    .unwrap_or(BOOL(0))
}

unsafe extern "system" fn factory_is_windowed_stereo_enabled(this: *mut c_void) -> BOOL {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f2) = unsafe { factory_ref(this) }.f2 else {
            return BOOL(0);
        };
        unsafe { (f2.vtable().IsWindowedStereoEnabled)(f2.as_raw()) }
    }))
    .unwrap_or(BOOL(0))
}

unsafe extern "system" fn factory_create_swap_chain_for_hwnd(
    this: *mut c_void,
    p_device: *mut c_void,
    hwnd: HWND,
    p_desc: *const DXGI_SWAP_CHAIN_DESC1,
    p_fullscreen_desc: *const DXGI_SWAP_CHAIN_FULLSCREEN_DESC,
    p_restrict_to_output: *mut c_void,
    pp_swap_chain: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f2) = unsafe { factory_ref(this) }.f2 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (f2.vtable().CreateSwapChainForHwnd)(
                f2.as_raw(),
                p_device,
                hwnd,
                p_desc,
                p_fullscreen_desc,
                p_restrict_to_output,
                pp_swap_chain,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_create_swap_chain_for_core_window(
    this: *mut c_void,
    p_device: *mut c_void,
    p_window: *mut c_void,
    p_desc: *const DXGI_SWAP_CHAIN_DESC1,
    p_restrict_to_output: *mut c_void,
    pp_swap_chain: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f2) = unsafe { factory_ref(this) }.f2 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (f2.vtable().CreateSwapChainForCoreWindow)(
                f2.as_raw(),
                p_device,
                p_window,
                p_desc,
                p_restrict_to_output,
                pp_swap_chain,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_get_shared_resource_adapter_luid(
    this: *mut c_void,
    h_resource: HANDLE,
    p_luid: *mut LUID,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f2) = unsafe { factory_ref(this) }.f2 else {
            return E_NOINTERFACE;
        };
        unsafe { (f2.vtable().GetSharedResourceAdapterLuid)(f2.as_raw(), h_resource, p_luid) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_reg_stereo_status_window(
    this: *mut c_void,
    window_handle: HWND,
    w_msg: u32,
    p_dw_cookie: *mut u32,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f2) = unsafe { factory_ref(this) }.f2 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (f2.vtable().RegisterStereoStatusWindow)(f2.as_raw(), window_handle, w_msg, p_dw_cookie)
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_reg_stereo_status_event(
    this: *mut c_void,
    h_event: HANDLE,
    p_dw_cookie: *mut u32,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f2) = unsafe { factory_ref(this) }.f2 else {
            return E_NOINTERFACE;
        };
        unsafe { (f2.vtable().RegisterStereoStatusEvent)(f2.as_raw(), h_event, p_dw_cookie) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_unreg_stereo_status(this: *mut c_void, cookie: u32) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(ref f2) = unsafe { factory_ref(this) }.f2 {
            unsafe { (f2.vtable().UnregisterStereoStatus)(f2.as_raw(), cookie) };
        }
    }));
}

unsafe extern "system" fn factory_reg_occlusion_status_window(
    this: *mut c_void,
    window_handle: HWND,
    w_msg: u32,
    p_dw_cookie: *mut u32,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f2) = unsafe { factory_ref(this) }.f2 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (f2.vtable().RegisterOcclusionStatusWindow)(
                f2.as_raw(),
                window_handle,
                w_msg,
                p_dw_cookie,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_reg_occlusion_status_event(
    this: *mut c_void,
    h_event: HANDLE,
    p_dw_cookie: *mut u32,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f2) = unsafe { factory_ref(this) }.f2 else {
            return E_NOINTERFACE;
        };
        unsafe { (f2.vtable().RegisterOcclusionStatusEvent)(f2.as_raw(), h_event, p_dw_cookie) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_unreg_occlusion_status(this: *mut c_void, cookie: u32) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(ref f2) = unsafe { factory_ref(this) }.f2 {
            unsafe { (f2.vtable().UnregisterOcclusionStatus)(f2.as_raw(), cookie) };
        }
    }));
}

unsafe extern "system" fn factory_create_swap_chain_for_composition(
    this: *mut c_void,
    p_device: *mut c_void,
    p_desc: *const DXGI_SWAP_CHAIN_DESC1,
    p_restrict_to_output: *mut c_void,
    pp_swap_chain: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f2) = unsafe { factory_ref(this) }.f2 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (f2.vtable().CreateSwapChainForComposition)(
                f2.as_raw(),
                p_device,
                p_desc,
                p_restrict_to_output,
                pp_swap_chain,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_get_creation_flags(
    this: *mut c_void,
) -> DXGI_CREATE_FACTORY_FLAGS {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f3) = unsafe { factory_ref(this) }.f3 else {
            return DXGI_CREATE_FACTORY_FLAGS(0);
        };
        unsafe { (f3.vtable().GetCreationFlags)(f3.as_raw()) }
    }))
    .unwrap_or(DXGI_CREATE_FACTORY_FLAGS(0))
}

unsafe extern "system" fn factory_enum_adapter_by_luid(
    this: *mut c_void,
    adapter_luid: LUID,
    riid: *const GUID,
    ppv_adapter: *mut *mut c_void,
) -> HRESULT {
    if ppv_adapter.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv_adapter = core::ptr::null_mut() };
    if this.is_null() || riid.is_null() {
        return E_POINTER;
    }

    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f4) = unsafe { factory_ref(this) }.f4 else {
            return E_NOINTERFACE;
        };
        let mut raw = core::ptr::null_mut();
        let hr = unsafe {
            (f4.vtable().EnumAdapterByLuid)(f4.as_raw(), adapter_luid, riid, &mut raw)
        };
        if hr.is_err() || raw.is_null() {
            return hr;
        }
        let req = unsafe { *riid };
        let label = format!(
            "IDXGIFactory4::EnumAdapterByLuid(0x{:08X}:{:08X})",
            adapter_luid.HighPart as u32, adapter_luid.LowPart
        );
        unsafe { *ppv_adapter = SpoofedDxgiAdapter::maybe_wrap_owned(&label, raw, &req) };
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_enum_warp_adapter(
    this: *mut c_void,
    riid: *const GUID,
    ppv_adapter: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f4) = unsafe { factory_ref(this) }.f4 else {
            return E_NOINTERFACE;
        };
        unsafe { (f4.vtable().EnumWarpAdapter)(f4.as_raw(), riid, ppv_adapter) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_check_feature_support(
    this: *mut c_void,
    feature: DXGI_FEATURE,
    p_feature_support_data: *mut c_void,
    feature_support_data_size: u32,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f5) = unsafe { factory_ref(this) }.f5 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (f5.vtable().CheckFeatureSupport)(
                f5.as_raw(),
                feature,
                p_feature_support_data,
                feature_support_data_size,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_enum_adapter_by_gpu_preference(
    this: *mut c_void,
    adapter_index: u32,
    gpu_preference: DXGI_GPU_PREFERENCE,
    riid: *const GUID,
    ppv_adapter: *mut *mut c_void,
) -> HRESULT {
    if ppv_adapter.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv_adapter = core::ptr::null_mut() };
    if this.is_null() || riid.is_null() {
        return E_POINTER;
    }

    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f6) = unsafe { factory_ref(this) }.f6 else {
            return E_NOINTERFACE;
        };
        let mut raw = core::ptr::null_mut();
        let hr = unsafe {
            (f6.vtable().EnumAdapterByGpuPreference)(
                f6.as_raw(),
                adapter_index,
                gpu_preference,
                riid,
                &mut raw,
            )
        };
        if hr.is_err() || raw.is_null() {
            return hr;
        }
        let req = unsafe { *riid };
        let label = format!(
            "IDXGIFactory6::EnumAdapterByGpuPreference({adapter_index}, {})",
            gpu_pref_name(gpu_preference)
        );
        unsafe { *ppv_adapter = SpoofedDxgiAdapter::maybe_wrap_owned(&label, raw, &req) };
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_reg_adapters_changed_event(
    this: *mut c_void,
    h_event: HANDLE,
    p_dw_cookie: *mut u32,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f7) = unsafe { factory_ref(this) }.f7 else {
            return E_NOINTERFACE;
        };
        unsafe { (f7.vtable().RegisterAdaptersChangedEvent)(f7.as_raw(), h_event, p_dw_cookie) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn factory_unreg_adapters_changed_event(
    this: *mut c_void,
    cookie: u32,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref f7) = unsafe { factory_ref(this) }.f7 else {
            return E_NOINTERFACE;
        };
        unsafe { (f7.vtable().UnregisterAdaptersChangedEvent)(f7.as_raw(), cookie) }
    }))
    .unwrap_or(HR_E_FAIL)
}

static FACTORY_VTBL: IDXGIFactory7_Vtbl = IDXGIFactory7_Vtbl {
    base__: IDXGIFactory6_Vtbl {
        base__: IDXGIFactory5_Vtbl {
            base__: IDXGIFactory4_Vtbl {
                base__: IDXGIFactory3_Vtbl {
                    base__: IDXGIFactory2_Vtbl {
                        base__: IDXGIFactory1_Vtbl {
                            base__: IDXGIFactory_Vtbl {
                                base__: IDXGIObject_Vtbl {
                                    base__: windows::core::IUnknown_Vtbl {
                                        QueryInterface: factory_query_interface,
                                        AddRef: factory_add_ref,
                                        Release: factory_release,
                                    },
                                    SetPrivateData: factory_set_private_data,
                                    SetPrivateDataInterface: factory_set_private_data_interface,
                                    GetPrivateData: factory_get_private_data,
                                    GetParent: factory_get_parent,
                                },
                                EnumAdapters: factory_enum_adapters,
                                MakeWindowAssociation: factory_make_window_association,
                                GetWindowAssociation: factory_get_window_association,
                                CreateSwapChain: factory_create_swap_chain,
                                CreateSoftwareAdapter: factory_create_software_adapter,
                            },
                            EnumAdapters1: factory_enum_adapters1,
                            IsCurrent: factory_is_current,
                        },
                        IsWindowedStereoEnabled: factory_is_windowed_stereo_enabled,
                        CreateSwapChainForHwnd: factory_create_swap_chain_for_hwnd,
                        CreateSwapChainForCoreWindow: factory_create_swap_chain_for_core_window,
                        GetSharedResourceAdapterLuid: factory_get_shared_resource_adapter_luid,
                        RegisterStereoStatusWindow: factory_reg_stereo_status_window,
                        RegisterStereoStatusEvent: factory_reg_stereo_status_event,
                        UnregisterStereoStatus: factory_unreg_stereo_status,
                        RegisterOcclusionStatusWindow: factory_reg_occlusion_status_window,
                        RegisterOcclusionStatusEvent: factory_reg_occlusion_status_event,
                        UnregisterOcclusionStatus: factory_unreg_occlusion_status,
                        CreateSwapChainForComposition: factory_create_swap_chain_for_composition,
                    },
                    GetCreationFlags: factory_get_creation_flags,
                },
                EnumAdapterByLuid: factory_enum_adapter_by_luid,
                EnumWarpAdapter: factory_enum_warp_adapter,
            },
            CheckFeatureSupport: factory_check_feature_support,
        },
        EnumAdapterByGpuPreference: factory_enum_adapter_by_gpu_preference,
    },
    RegisterAdaptersChangedEvent: factory_reg_adapters_changed_event,
    UnregisterAdaptersChangedEvent: factory_unreg_adapters_changed_event,
};

// ============================================================================
// Intercepted DXGI factory creation entry points
// ============================================================================

unsafe fn wrap_factory_out(
    source: &str,
    hr: HRESULT,
    riid: *const GUID,
    pp_factory: *mut *mut c_void,
) -> HRESULT {
    if hr.is_err() || riid.is_null() || pp_factory.is_null() {
        return hr;
    }
    let raw = unsafe { *pp_factory };
    if raw.is_null() {
        return hr;
    }
    if !config::get().emulation.enabled {
        logger::info(&format!("{source}: emulation disabled, returning real factory"));
        return hr;
    }
    let req = unsafe { *riid };
    let wrapped = unsafe { SpoofedDxgiFactory::maybe_wrap_owned(source, raw, &req) };
    unsafe { *pp_factory = wrapped };
    crate::d3d12_hooks::ensure_hooks_installed();
    hr
}

pub unsafe fn create_dxgi_factory(riid: *const GUID, pp_factory: *mut *mut c_void) -> HRESULT {
    let Some(real) = proxy::get_real() else {
        return HR_E_FAIL;
    };
    let Some(func) = real.create_dxgi_factory else {
        return HR_E_NOTIMPL;
    };
    let hr = unsafe { func(riid, pp_factory) };
    unsafe { wrap_factory_out("CreateDXGIFactory", hr, riid, pp_factory) }
}

pub unsafe fn create_dxgi_factory1(riid: *const GUID, pp_factory: *mut *mut c_void) -> HRESULT {
    let Some(real) = proxy::get_real() else {
        return HR_E_FAIL;
    };
    let Some(func) = real.create_dxgi_factory1 else {
        return HR_E_NOTIMPL;
    };
    let hr = unsafe { func(riid, pp_factory) };
    unsafe { wrap_factory_out("CreateDXGIFactory1", hr, riid, pp_factory) }
}

pub unsafe fn create_dxgi_factory2(
    flags: u32,
    riid: *const GUID,
    pp_factory: *mut *mut c_void,
) -> HRESULT {
    let Some(real) = proxy::get_real() else {
        return HR_E_FAIL;
    };
    let Some(func) = real.create_dxgi_factory2 else {
        return HR_E_NOTIMPL;
    };
    let hr = unsafe { func(flags, riid, pp_factory) };
    let label = format!("CreateDXGIFactory2(flags=0x{flags:X})");
    unsafe { wrap_factory_out(&label, hr, riid, pp_factory) }
}
