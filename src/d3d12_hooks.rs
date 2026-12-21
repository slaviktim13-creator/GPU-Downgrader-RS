//! Direct3D 12 device interception (`D3D12CreateDevice`), safe unwrapping of
//! `SpoofedDxgiAdapter`, manual `#[repr(C)]` COM wrapper for `ID3D12Device`..`ID3D12Device10`,
//! and zero-vtable-patch lifetime tracking for created resources and heaps via
//! `ID3D12Object::SetPrivateDataInterface`.
//!
//! Why `SetPrivateDataInterface` instead of wrapping `ID3D12Resource` / `ID3D12Heap`?
//! Games pass resources and heaps straight into `ID3D12GraphicsCommandList`, SRV/RTV/UAV
//! descriptors, `ResourceBarrier`, `MakeResident`, etc. Returning the authentic driver
//! pointer guarantees zero crashes inside `d3d12core.dll` / `nvwgf2umx.dll`, while the
//! attached `IUnknown` sentinel token fires `vram_limiter::release_resource` exactly once
//! when the driver and application drop the final reference.

use core::ffi::{c_char, c_void, CStr};
use core::mem::ManuallyDrop;
use core::sync::atomic::{fence, AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::collections::HashSet;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Mutex, OnceLock};

use windows::core::{BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCSTR, PCWSTR};
use windows::Win32::Foundation::{
    E_NOINTERFACE, E_POINTER, FARPROC, HANDLE, HMODULE, LUID, S_OK,
};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_BACKGROUND_PROCESSING_MODE, D3D12_BARRIER_LAYOUT,
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS, D3D12_CLEAR_VALUE,
    D3D12_COMMAND_LIST_FLAGS, D3D12_COMMAND_LIST_TYPE, D3D12_COMMAND_QUEUE_DESC,
    D3D12_COMMAND_SIGNATURE_DESC, D3D12_COMPUTE_PIPELINE_STATE_DESC,
    D3D12_CONSTANT_BUFFER_VIEW_DESC, D3D12_CPU_DESCRIPTOR_HANDLE,
    D3D12_DEPTH_STENCIL_VIEW_DESC, D3D12_DESCRIPTOR_HEAP_DESC, D3D12_DESCRIPTOR_HEAP_TYPE,
    D3D12_DRIVER_MATCHING_IDENTIFIER_STATUS, D3D12_FEATURE, D3D12_FENCE_FLAGS,
    D3D12_GRAPHICS_PIPELINE_STATE_DESC, D3D12_HEAP_DESC, D3D12_HEAP_FLAGS,
    D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_CUSTOM, D3D12_HEAP_TYPE_DEFAULT,
    D3D12_HEAP_TYPE_GPU_UPLOAD, D3D12_MEASUREMENTS_ACTION, D3D12_MEMORY_POOL_L1,
    D3D12_META_COMMAND_DESC, D3D12_META_COMMAND_PARAMETER_DESC,
    D3D12_META_COMMAND_PARAMETER_STAGE, D3D12_MULTIPLE_FENCE_WAIT_FLAGS,
    D3D12_PACKED_MIP_INFO, D3D12_PIPELINE_STATE_STREAM_DESC,
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_PROTECTED_RESOURCE_SESSION_DESC,
    D3D12_PROTECTED_RESOURCE_SESSION_DESC1, D3D12_QUERY_HEAP_DESC,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO, D3D12_RENDER_TARGET_VIEW_DESC,
    D3D12_RESIDENCY_FLAGS, D3D12_RESIDENCY_PRIORITY, D3D12_RESOURCE_ALLOCATION_INFO,
    D3D12_RESOURCE_ALLOCATION_INFO1, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DESC1,
    D3D12_RESOURCE_STATES, D3D12_SAMPLER_DESC, D3D12_SERIALIZED_DATA_DRIVER_MATCHING_IDENTIFIER,
    D3D12_SERIALIZED_DATA_TYPE, D3D12_SHADER_CACHE_CONTROL_FLAGS,
    D3D12_SHADER_CACHE_KIND_FLAGS, D3D12_SHADER_CACHE_SESSION_DESC,
    D3D12_SHADER_RESOURCE_VIEW_DESC, D3D12_STATE_OBJECT_DESC, D3D12_SUBRESOURCE_TILING,
    D3D12_TILE_SHAPE, D3D12_UNORDERED_ACCESS_VIEW_DESC, ID3D12Device, ID3D12Device1,
    ID3D12Device10, ID3D12Device10_Vtbl, ID3D12Device12, ID3D12Device1_Vtbl, ID3D12Device2,
    ID3D12Device2_Vtbl, ID3D12Device3, ID3D12Device3_Vtbl, ID3D12Device4, ID3D12Device4_Vtbl,
    ID3D12Device5, ID3D12Device5_Vtbl, ID3D12Device6, ID3D12Device6_Vtbl, ID3D12Device7,
    ID3D12Device7_Vtbl, ID3D12Device8, ID3D12Device8_Vtbl, ID3D12Device9, ID3D12Device9_Vtbl,
    ID3D12Device_Vtbl, ID3D12Object, ID3D12Object_Vtbl,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{
    VirtualProtect, VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_EXECUTE_READ,
    PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_PROTECTION_FLAGS, PAGE_READONLY,
    PAGE_READWRITE, PAGE_WRITECOPY,
};
use windows::Win32::System::ProcessStatus::EnumProcessModules;
use windows::Win32::System::Threading::GetCurrentProcess;

use crate::config;
use crate::logger;
use crate::proxy::HR_E_FAIL;
use crate::vram_limiter::{self, VramReservation, MIB};

type FnD3D12CreateDevice = unsafe extern "system" fn(
    p_adapter: *mut c_void,
    minimum_feature_level: D3D_FEATURE_LEVEL,
    riid: *const GUID,
    pp_device: *mut *mut c_void,
) -> HRESULT;

type FnGetProcAddress =
    unsafe extern "system" fn(h_module: HMODULE, lp_proc_name: *const c_char) -> FARPROC;

/// Private GUID used for `ID3D12Object::SetPrivateDataInterface` VRAM lifetime tokens.
const VRAM_TOKEN_GUID: GUID = GUID::from_u128(0x7d4c_9a1e_2b83_4f51_9e60_3c1b_8a4d_5f02);

static REAL_D3D12_CREATE_DEVICE: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
static REAL_GET_PROC_ADDRESS: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
static PATCH_MUTEX: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();

fn patch_registry() -> &'static Mutex<HashSet<usize>> {
    PATCH_MUTEX.get_or_init(|| Mutex::new(HashSet::new()))
}

// ============================================================================
// D3D12 hardware feature downgrading integration (Step 4)
// ============================================================================

/// Hook invoked by `SpoofedD3D12Device::CheckFeatureSupport` after the real
/// runtime fills `p_feature_support_data`.
fn on_check_feature_support(
    feature: D3D12_FEATURE,
    p_feature_support_data: *mut c_void,
    feature_support_data_size: u32,
) {
    unsafe {
        crate::feature_downgrade::apply_feature_downgrade(
            feature,
            p_feature_support_data,
            feature_support_data_size,
        );
    }
}

// ============================================================================
// Local VRAM classification helpers
// ============================================================================

fn is_local_vram_heap(props: &D3D12_HEAP_PROPERTIES) -> bool {
    match props.Type {
        D3D12_HEAP_TYPE_DEFAULT | D3D12_HEAP_TYPE_GPU_UPLOAD => true,
        D3D12_HEAP_TYPE_CUSTOM => props.MemoryPoolPreference == D3D12_MEMORY_POOL_L1,
        // UPLOAD and READBACK heaps reside in host system RAM (DXGI NON_LOCAL).
        _ => false,
    }
}

fn is_valid_tracked_size(size_bytes: u64) -> bool {
    size_bytes > 0 && size_bytes != u64::MAX
}

// ============================================================================
// Zero-vtable-patch VRAM lifetime sentinel COM object
// ============================================================================

#[repr(C)]
struct VramLifetimeToken {
    vtbl: *const IUnknown_Vtbl,
    ref_count: AtomicU32,
    tracked_key: usize,
    active: AtomicBool,
}

unsafe fn token_ref<'a>(this: *mut c_void) -> &'a VramLifetimeToken {
    unsafe { &*(this as *const VramLifetimeToken) }
}

unsafe extern "system" fn token_query_interface(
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
    if unsafe { *iid } == IUnknown::IID {
        unsafe { token_add_ref(this) };
        unsafe { *ppv = this };
        return S_OK;
    }
    E_NOINTERFACE
}

unsafe extern "system" fn token_add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    unsafe { token_ref(this) }
        .ref_count
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

unsafe extern "system" fn token_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let obj = unsafe { token_ref(this) };
    let prev = obj.ref_count.fetch_sub(1, Ordering::Release);
    if prev == 1 {
        fence(Ordering::Acquire);
        let token = unsafe { Box::from_raw(this as *mut VramLifetimeToken) };
        if token.active.load(Ordering::Acquire) {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let _ = vram_limiter::release_resource(token.tracked_key);
            }));
        }
    }
    prev - 1
}

static TOKEN_VTBL: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: token_query_interface,
    AddRef: token_add_ref,
    Release: token_release,
};

/// Attaches a `VramLifetimeToken` to the newly created `ID3D12Resource` or `ID3D12Heap`
/// via `ID3D12Object::SetPrivateDataInterface`. On success, commits the reservation;
/// on failure, cancels the reservation immediately so accounting never leaks.
unsafe fn attach_vram_token(label: &str, raw_object: *mut c_void, reservation: VramReservation) {
    if raw_object.is_null() {
        reservation.cancel();
        return;
    }

    let key = reservation.id() as usize;
    let bytes = reservation.bytes();

    // Borrow caller's owned ref without dropping it.
    let unk = ManuallyDrop::new(unsafe { IUnknown::from_raw(raw_object) });
    let Ok(obj) = unk.cast::<ID3D12Object>() else {
        logger::warn(&format!(
            "{label}: created object does not implement ID3D12Object; cancelling VRAM tracking for {} KiB",
            bytes / 1024
        ));
        reservation.cancel();
        return;
    };

    let token_ptr = Box::into_raw(Box::new(VramLifetimeToken {
        vtbl: &TOKEN_VTBL,
        ref_count: AtomicU32::new(1),
        tracked_key: key,
        active: AtomicBool::new(false),
    }));

    let hr = unsafe {
        (obj.vtable().SetPrivateDataInterface)(
            obj.as_raw(),
            &VRAM_TOKEN_GUID,
            token_ptr as *mut c_void,
        )
    };

    if hr.is_ok() {
        // Commit BEFORE releasing our local token ref so `tracked_key` is already
        // registered in `vram_limiter` before the token could ever fire release.
        reservation.commit(key);
        unsafe { (*token_ptr).active.store(true, Ordering::Release) };
        let snap = vram_limiter::snapshot();
        logger::debug(&format!(
            "{label}: tracked +{} KiB (key=0x{key:X}, current={} MiB, peak={} MiB, budget={} MiB, hard_limit={} MiB)",
            bytes / 1024,
            snap.current_allocated_bytes / MIB,
            snap.peak_allocated_bytes / MIB,
            snap.reported_budget_bytes / MIB,
            snap.hard_limit_bytes / MIB,
        ));
    } else {
        logger::warn(&format!(
            "{label}: SetPrivateDataInterface failed (hr=0x{:08X}); rolling back {} KiB reservation",
            hr.0 as u32,
            bytes / 1024
        ));
        reservation.cancel();
    }

    // Release our local ref: on success the D3D12 object holds ref=1; on failure ref drops 1->0 and frees the box.
    unsafe { token_release(token_ptr as *mut c_void) };
}

// ============================================================================
// SpoofedD3D12Device (ID3D12Device .. ID3D12Device10)
// ============================================================================

fn is_device_iid(iid: &GUID) -> bool {
    *iid == ID3D12Device::IID
        || *iid == ID3D12Device1::IID
        || *iid == ID3D12Device2::IID
        || *iid == ID3D12Device3::IID
        || *iid == ID3D12Device4::IID
        || *iid == ID3D12Device5::IID
        || *iid == ID3D12Device6::IID
        || *iid == ID3D12Device7::IID
        || *iid == ID3D12Device8::IID
        || *iid == ID3D12Device9::IID
        || *iid == ID3D12Device10::IID
}

#[repr(C)]
struct SpoofedD3D12Device {
    vtbl: *const ID3D12Device10_Vtbl,
    ref_count: AtomicU32,
    unknown: IUnknown,
    d0: ID3D12Device,
    d1: Option<ID3D12Device1>,
    d2: Option<ID3D12Device2>,
    d3: Option<ID3D12Device3>,
    d4: Option<ID3D12Device4>,
    d5: Option<ID3D12Device5>,
    d6: Option<ID3D12Device6>,
    d7: Option<ID3D12Device7>,
    d8: Option<ID3D12Device8>,
    d9: Option<ID3D12Device9>,
    d10: Option<ID3D12Device10>,
    d12: Option<ID3D12Device12>,
}

impl SpoofedD3D12Device {
    fn supports_iid(&self, iid: &GUID) -> bool {
        if *iid == IUnknown::IID || *iid == ID3D12Object::IID || *iid == ID3D12Device::IID {
            return true;
        }
        if *iid == ID3D12Device1::IID {
            return self.d1.is_some();
        }
        if *iid == ID3D12Device2::IID {
            return self.d2.is_some();
        }
        if *iid == ID3D12Device3::IID {
            return self.d3.is_some();
        }
        if *iid == ID3D12Device4::IID {
            return self.d4.is_some();
        }
        if *iid == ID3D12Device5::IID {
            return self.d5.is_some();
        }
        if *iid == ID3D12Device6::IID {
            return self.d6.is_some();
        }
        if *iid == ID3D12Device7::IID {
            return self.d7.is_some();
        }
        if *iid == ID3D12Device8::IID {
            return self.d8.is_some();
        }
        if *iid == ID3D12Device9::IID {
            return self.d9.is_some();
        }
        if *iid == ID3D12Device10::IID {
            return self.d10.is_some();
        }
        false
    }

    fn highest_version(&self) -> u8 {
        if self.d10.is_some() {
            10
        } else if self.d9.is_some() {
            9
        } else if self.d8.is_some() {
            8
        } else if self.d7.is_some() {
            7
        } else if self.d6.is_some() {
            6
        } else if self.d5.is_some() {
            5
        } else if self.d4.is_some() {
            4
        } else if self.d3.is_some() {
            3
        } else if self.d2.is_some() {
            2
        } else if self.d1.is_some() {
            1
        } else {
            0
        }
    }

    unsafe fn maybe_wrap_owned(source: &str, raw: *mut c_void, riid: &GUID) -> *mut c_void {
        if raw.is_null() {
            return raw;
        }
        if *riid != IUnknown::IID && *riid != ID3D12Object::IID && !is_device_iid(riid) {
            return raw;
        }

        let unk = ManuallyDrop::new(unsafe { IUnknown::from_raw(raw) });
        let Ok(d0) = unk.cast::<ID3D12Device>() else {
            return raw;
        };

        let wrapper = Self {
            vtbl: &DEVICE_VTBL,
            ref_count: AtomicU32::new(1),
            unknown: ManuallyDrop::into_inner(unk),
            d1: d0.cast::<ID3D12Device1>().ok(),
            d2: d0.cast::<ID3D12Device2>().ok(),
            d3: d0.cast::<ID3D12Device3>().ok(),
            d4: d0.cast::<ID3D12Device4>().ok(),
            d5: d0.cast::<ID3D12Device5>().ok(),
            d6: d0.cast::<ID3D12Device6>().ok(),
            d7: d0.cast::<ID3D12Device7>().ok(),
            d8: d0.cast::<ID3D12Device8>().ok(),
            d9: d0.cast::<ID3D12Device9>().ok(),
            d10: d0.cast::<ID3D12Device10>().ok(),
            d12: d0.cast::<ID3D12Device12>().ok(),
            d0,
        };

        if !wrapper.supports_iid(riid) {
            let Self {
                unknown,
                d0,
                d1,
                d2,
                d3,
                d4,
                d5,
                d6,
                d7,
                d8,
                d9,
                d10,
                d12,
                ..
            } = wrapper;
            drop(d12);
            drop(d10);
            drop(d9);
            drop(d8);
            drop(d7);
            drop(d6);
            drop(d5);
            drop(d4);
            drop(d3);
            drop(d2);
            drop(d1);
            drop(d0);
            return unknown.into_raw();
        }

        logger::info(&format!(
            "{source}: wrapped D3D12 device (up to ID3D12Device{}) -> SpoofedD3D12Device (alloc_info3={})",
            wrapper.highest_version(),
            wrapper.d12.is_some(),
        ));
        Box::into_raw(Box::new(wrapper)) as *mut c_void
    }

    unsafe fn alloc_size_desc(&self, visible_mask: u32, p_desc: *const D3D12_RESOURCE_DESC) -> u64 {
        let mut info = D3D12_RESOURCE_ALLOCATION_INFO::default();
        unsafe {
            (self.d0.vtable().GetResourceAllocationInfo)(
                self.d0.as_raw(),
                &mut info,
                visible_mask,
                1,
                p_desc,
            )
        };
        info.SizeInBytes
    }

    unsafe fn alloc_size_desc1(
        &self,
        visible_mask: u32,
        p_desc: *const D3D12_RESOURCE_DESC1,
    ) -> u64 {
        let Some(ref d8) = self.d8 else {
            return 0;
        };
        let mut info = D3D12_RESOURCE_ALLOCATION_INFO::default();
        unsafe {
            (d8.vtable().GetResourceAllocationInfo2)(
                d8.as_raw(),
                &mut info,
                visible_mask,
                1,
                p_desc,
                core::ptr::null_mut(),
            )
        };
        info.SizeInBytes
    }

    unsafe fn alloc_size_desc1_castable(
        &self,
        visible_mask: u32,
        p_desc: *const D3D12_RESOURCE_DESC1,
        num_castable_formats: u32,
        p_castable_formats: *const DXGI_FORMAT,
    ) -> u64 {
        if let Some(ref d12) = self.d12 {
            let mut info = D3D12_RESOURCE_ALLOCATION_INFO::default();
            let counts = [num_castable_formats];
            let lists = [p_castable_formats];
            unsafe {
                (d12.vtable().GetResourceAllocationInfo3)(
                    d12.as_raw(),
                    &mut info,
                    visible_mask,
                    1,
                    p_desc,
                    counts.as_ptr(),
                    lists.as_ptr(),
                    core::ptr::null_mut(),
                )
            };
            return info.SizeInBytes;
        }
        unsafe { self.alloc_size_desc1(visible_mask, p_desc) }
    }
}

unsafe fn dev_ref<'a>(this: *mut c_void) -> &'a SpoofedD3D12Device {
    unsafe { &*(this as *const SpoofedD3D12Device) }
}

unsafe extern "system" fn dev_query_interface(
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
        let obj = unsafe { dev_ref(this) };
        let req = unsafe { *iid };
        if req == IUnknown::IID || req == ID3D12Object::IID || is_device_iid(&req) {
            if obj.supports_iid(&req) {
                unsafe { dev_add_ref(this) };
                unsafe { *ppv = this };
                return S_OK;
            }
            return E_NOINTERFACE;
        }
        unsafe { (obj.unknown.vtable().QueryInterface)(obj.unknown.as_raw(), iid, ppv) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    unsafe { dev_ref(this) }
        .ref_count
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

unsafe extern "system" fn dev_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let obj = unsafe { dev_ref(this) };
    let prev = obj.ref_count.fetch_sub(1, Ordering::Release);
    if prev == 1 {
        fence(Ordering::Acquire);
        unsafe { drop(Box::from_raw(this as *mut SpoofedD3D12Device)) };
    }
    prev - 1
}

// --- ID3D12Object ---
unsafe extern "system" fn dev_get_private_data(
    this: *mut c_void,
    guid: *const GUID,
    p_data_size: *mut u32,
    p_data: *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().base__.GetPrivateData)(d0.as_raw(), guid, p_data_size, p_data) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_set_private_data(
    this: *mut c_void,
    guid: *const GUID,
    data_size: u32,
    p_data: *const c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().base__.SetPrivateData)(d0.as_raw(), guid, data_size, p_data) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_set_private_data_interface(
    this: *mut c_void,
    guid: *const GUID,
    p_data: *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().base__.SetPrivateDataInterface)(d0.as_raw(), guid, p_data) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_set_name(this: *mut c_void, name: PCWSTR) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().base__.SetName)(d0.as_raw(), name) }
    }))
    .unwrap_or(HR_E_FAIL)
}

// --- ID3D12Device ---
unsafe extern "system" fn dev_get_node_count(this: *mut c_void) -> u32 {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().GetNodeCount)(d0.as_raw()) }
    }))
    .unwrap_or(0)
}

unsafe extern "system" fn dev_create_command_queue(
    this: *mut c_void,
    p_desc: *const D3D12_COMMAND_QUEUE_DESC,
    riid: *const GUID,
    pp_command_queue: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().CreateCommandQueue)(d0.as_raw(), p_desc, riid, pp_command_queue) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_command_allocator(
    this: *mut c_void,
    list_type: D3D12_COMMAND_LIST_TYPE,
    riid: *const GUID,
    pp_command_allocator: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CreateCommandAllocator)(
                d0.as_raw(),
                list_type,
                riid,
                pp_command_allocator,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_graphics_pipeline_state(
    this: *mut c_void,
    p_desc: *const D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    riid: *const GUID,
    pp_pipeline_state: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CreateGraphicsPipelineState)(d0.as_raw(), p_desc, riid, pp_pipeline_state)
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_compute_pipeline_state(
    this: *mut c_void,
    p_desc: *const D3D12_COMPUTE_PIPELINE_STATE_DESC,
    riid: *const GUID,
    pp_pipeline_state: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CreateComputePipelineState)(d0.as_raw(), p_desc, riid, pp_pipeline_state)
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_command_list(
    this: *mut c_void,
    node_mask: u32,
    list_type: D3D12_COMMAND_LIST_TYPE,
    p_command_allocator: *mut c_void,
    p_initial_state: *mut c_void,
    riid: *const GUID,
    pp_command_list: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CreateCommandList)(
                d0.as_raw(),
                node_mask,
                list_type,
                p_command_allocator,
                p_initial_state,
                riid,
                pp_command_list,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_check_feature_support(
    this: *mut c_void,
    feature: D3D12_FEATURE,
    p_feature_support_data: *mut c_void,
    feature_support_data_size: u32,
) -> HRESULT {
    if this.is_null() {
        return E_POINTER;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        let hr = unsafe {
            (d0.vtable().CheckFeatureSupport)(
                d0.as_raw(),
                feature,
                p_feature_support_data,
                feature_support_data_size,
            )
        };
        if hr.is_ok() {
            on_check_feature_support(feature, p_feature_support_data, feature_support_data_size);
        }
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_descriptor_heap(
    this: *mut c_void,
    p_descriptor_heap_desc: *const D3D12_DESCRIPTOR_HEAP_DESC,
    riid: *const GUID,
    ppv_heap: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CreateDescriptorHeap)(d0.as_raw(), p_descriptor_heap_desc, riid, ppv_heap)
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_get_descriptor_handle_increment_size(
    this: *mut c_void,
    descriptor_heap_type: D3D12_DESCRIPTOR_HEAP_TYPE,
) -> u32 {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().GetDescriptorHandleIncrementSize)(d0.as_raw(), descriptor_heap_type) }
    }))
    .unwrap_or(0)
}

unsafe extern "system" fn dev_create_root_signature(
    this: *mut c_void,
    node_mask: u32,
    p_blob_with_root_signature: *const c_void,
    blob_length_in_bytes: usize,
    riid: *const GUID,
    ppv_root_signature: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CreateRootSignature)(
                d0.as_raw(),
                node_mask,
                p_blob_with_root_signature,
                blob_length_in_bytes,
                riid,
                ppv_root_signature,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_cbv(
    this: *mut c_void,
    p_desc: *const D3D12_CONSTANT_BUFFER_VIEW_DESC,
    dest_descriptor: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().CreateConstantBufferView)(d0.as_raw(), p_desc, dest_descriptor) };
    }));
}

unsafe extern "system" fn dev_create_srv(
    this: *mut c_void,
    p_resource: *mut c_void,
    p_desc: *const D3D12_SHADER_RESOURCE_VIEW_DESC,
    dest_descriptor: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CreateShaderResourceView)(d0.as_raw(), p_resource, p_desc, dest_descriptor)
        };
    }));
}

unsafe extern "system" fn dev_create_uav(
    this: *mut c_void,
    p_resource: *mut c_void,
    p_counter_resource: *mut c_void,
    p_desc: *const D3D12_UNORDERED_ACCESS_VIEW_DESC,
    dest_descriptor: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CreateUnorderedAccessView)(
                d0.as_raw(),
                p_resource,
                p_counter_resource,
                p_desc,
                dest_descriptor,
            )
        };
    }));
}

unsafe extern "system" fn dev_create_rtv(
    this: *mut c_void,
    p_resource: *mut c_void,
    p_desc: *const D3D12_RENDER_TARGET_VIEW_DESC,
    dest_descriptor: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CreateRenderTargetView)(d0.as_raw(), p_resource, p_desc, dest_descriptor)
        };
    }));
}

unsafe extern "system" fn dev_create_dsv(
    this: *mut c_void,
    p_resource: *mut c_void,
    p_desc: *const D3D12_DEPTH_STENCIL_VIEW_DESC,
    dest_descriptor: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CreateDepthStencilView)(d0.as_raw(), p_resource, p_desc, dest_descriptor)
        };
    }));
}

unsafe extern "system" fn dev_create_sampler(
    this: *mut c_void,
    p_desc: *const D3D12_SAMPLER_DESC,
    dest_descriptor: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().CreateSampler)(d0.as_raw(), p_desc, dest_descriptor) };
    }));
}

unsafe extern "system" fn dev_copy_descriptors(
    this: *mut c_void,
    num_dest_descriptor_ranges: u32,
    p_dest_descriptor_range_starts: *const D3D12_CPU_DESCRIPTOR_HANDLE,
    p_dest_descriptor_range_sizes: *const u32,
    num_src_descriptor_ranges: u32,
    p_src_descriptor_range_starts: *const D3D12_CPU_DESCRIPTOR_HANDLE,
    p_src_descriptor_range_sizes: *const u32,
    descriptor_heaps_type: D3D12_DESCRIPTOR_HEAP_TYPE,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CopyDescriptors)(
                d0.as_raw(),
                num_dest_descriptor_ranges,
                p_dest_descriptor_range_starts,
                p_dest_descriptor_range_sizes,
                num_src_descriptor_ranges,
                p_src_descriptor_range_starts,
                p_src_descriptor_range_sizes,
                descriptor_heaps_type,
            )
        };
    }));
}

unsafe extern "system" fn dev_copy_descriptors_simple(
    this: *mut c_void,
    num_descriptors: u32,
    dest_descriptor_range_start: D3D12_CPU_DESCRIPTOR_HANDLE,
    src_descriptor_range_start: D3D12_CPU_DESCRIPTOR_HANDLE,
    descriptor_heaps_type: D3D12_DESCRIPTOR_HEAP_TYPE,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CopyDescriptorsSimple)(
                d0.as_raw(),
                num_descriptors,
                dest_descriptor_range_start,
                src_descriptor_range_start,
                descriptor_heaps_type,
            )
        };
    }));
}

unsafe extern "system" fn dev_get_resource_allocation_info(
    this: *mut c_void,
    result: *mut D3D12_RESOURCE_ALLOCATION_INFO,
    visible_mask: u32,
    num_resource_descs: u32,
    p_resource_descs: *const D3D12_RESOURCE_DESC,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().GetResourceAllocationInfo)(
                d0.as_raw(),
                result,
                visible_mask,
                num_resource_descs,
                p_resource_descs,
            )
        };
    }));
}

unsafe extern "system" fn dev_get_custom_heap_properties(
    this: *mut c_void,
    result: *mut D3D12_HEAP_PROPERTIES,
    node_mask: u32,
    heap_type: windows::Win32::Graphics::Direct3D12::D3D12_HEAP_TYPE,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().GetCustomHeapProperties)(d0.as_raw(), result, node_mask, heap_type)
        };
    }));
}

unsafe extern "system" fn dev_create_committed_resource(
    this: *mut c_void,
    p_heap_properties: *const D3D12_HEAP_PROPERTIES,
    heap_flags: D3D12_HEAP_FLAGS,
    p_desc: *const D3D12_RESOURCE_DESC,
    initial_resource_state: D3D12_RESOURCE_STATES,
    p_optimized_clear_value: *const D3D12_CLEAR_VALUE,
    riid_resource: *const GUID,
    ppv_resource: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() {
        return E_POINTER;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let dev = unsafe { dev_ref(this) };
        let should_track = !ppv_resource.is_null()
            && !p_heap_properties.is_null()
            && !p_desc.is_null()
            && is_local_vram_heap(unsafe { &*p_heap_properties });

        let reservation = if should_track {
            let props = unsafe { &*p_heap_properties };
            let size = unsafe { dev.alloc_size_desc(props.VisibleNodeMask, p_desc) };
            if is_valid_tracked_size(size) {
                match vram_limiter::reserve(size) {
                    Ok(res) => Some(res),
                    Err(oom) => {
                        unsafe { *ppv_resource = core::ptr::null_mut() };
                        return oom;
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let hr = unsafe {
            (dev.d0.vtable().CreateCommittedResource)(
                dev.d0.as_raw(),
                p_heap_properties,
                heap_flags,
                p_desc,
                initial_resource_state,
                p_optimized_clear_value,
                riid_resource,
                ppv_resource,
            )
        };

        if let Some(res) = reservation {
            if hr.is_ok() && !ppv_resource.is_null() {
                unsafe { attach_vram_token("CreateCommittedResource", *ppv_resource, res) };
            } else {
                res.cancel();
            }
        }
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_heap(
    this: *mut c_void,
    p_desc: *const D3D12_HEAP_DESC,
    riid: *const GUID,
    ppv_heap: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() {
        return E_POINTER;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let dev = unsafe { dev_ref(this) };
        let reservation = if !ppv_heap.is_null() && !p_desc.is_null() {
            let desc = unsafe { &*p_desc };
            if is_local_vram_heap(&desc.Properties) && is_valid_tracked_size(desc.SizeInBytes) {
                match vram_limiter::reserve(desc.SizeInBytes) {
                    Ok(res) => Some(res),
                    Err(oom) => {
                        unsafe { *ppv_heap = core::ptr::null_mut() };
                        return oom;
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let hr = unsafe { (dev.d0.vtable().CreateHeap)(dev.d0.as_raw(), p_desc, riid, ppv_heap) };

        if let Some(res) = reservation {
            if hr.is_ok() && !ppv_heap.is_null() {
                unsafe { attach_vram_token("CreateHeap", *ppv_heap, res) };
            } else {
                res.cancel();
            }
        }
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_placed_resource(
    this: *mut c_void,
    p_heap: *mut c_void,
    heap_offset: u64,
    p_desc: *const D3D12_RESOURCE_DESC,
    initial_state: D3D12_RESOURCE_STATES,
    p_optimized_clear_value: *const D3D12_CLEAR_VALUE,
    riid: *const GUID,
    ppv_resource: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CreatePlacedResource)(
                d0.as_raw(),
                p_heap,
                heap_offset,
                p_desc,
                initial_state,
                p_optimized_clear_value,
                riid,
                ppv_resource,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_reserved_resource(
    this: *mut c_void,
    p_desc: *const D3D12_RESOURCE_DESC,
    initial_state: D3D12_RESOURCE_STATES,
    p_optimized_clear_value: *const D3D12_CLEAR_VALUE,
    riid: *const GUID,
    ppv_resource: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CreateReservedResource)(
                d0.as_raw(),
                p_desc,
                initial_state,
                p_optimized_clear_value,
                riid,
                ppv_resource,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_shared_handle(
    this: *mut c_void,
    p_object: *mut c_void,
    p_attributes: *const SECURITY_ATTRIBUTES,
    access: u32,
    name: PCWSTR,
    p_handle: *mut HANDLE,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CreateSharedHandle)(
                d0.as_raw(),
                p_object,
                p_attributes,
                access,
                name,
                p_handle,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_open_shared_handle(
    this: *mut c_void,
    nt_handle: HANDLE,
    riid: *const GUID,
    ppv_obj: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().OpenSharedHandle)(d0.as_raw(), nt_handle, riid, ppv_obj) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_open_shared_handle_by_name(
    this: *mut c_void,
    name: PCWSTR,
    access: u32,
    p_nt_handle: *mut HANDLE,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().OpenSharedHandleByName)(d0.as_raw(), name, access, p_nt_handle) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_make_resident(
    this: *mut c_void,
    num_objects: u32,
    pp_objects: *const *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().MakeResident)(d0.as_raw(), num_objects, pp_objects) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_evict(
    this: *mut c_void,
    num_objects: u32,
    pp_objects: *const *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().Evict)(d0.as_raw(), num_objects, pp_objects) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_fence(
    this: *mut c_void,
    initial_value: u64,
    flags: D3D12_FENCE_FLAGS,
    riid: *const GUID,
    pp_fence: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().CreateFence)(d0.as_raw(), initial_value, flags, riid, pp_fence) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_get_device_removed_reason(this: *mut c_void) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().GetDeviceRemovedReason)(d0.as_raw()) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_get_copyable_footprints(
    this: *mut c_void,
    p_resource_desc: *const D3D12_RESOURCE_DESC,
    first_subresource: u32,
    num_subresources: u32,
    base_offset: u64,
    p_layouts: *mut D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    p_num_rows: *mut u32,
    p_row_size_in_bytes: *mut u64,
    p_total_bytes: *mut u64,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().GetCopyableFootprints)(
                d0.as_raw(),
                p_resource_desc,
                first_subresource,
                num_subresources,
                base_offset,
                p_layouts,
                p_num_rows,
                p_row_size_in_bytes,
                p_total_bytes,
            )
        };
    }));
}

unsafe extern "system" fn dev_create_query_heap(
    this: *mut c_void,
    p_desc: *const D3D12_QUERY_HEAP_DESC,
    riid: *const GUID,
    ppv_heap: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().CreateQueryHeap)(d0.as_raw(), p_desc, riid, ppv_heap) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_set_stable_power_state(this: *mut c_void, enable: BOOL) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().SetStablePowerState)(d0.as_raw(), enable) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_command_signature(
    this: *mut c_void,
    p_desc: *const D3D12_COMMAND_SIGNATURE_DESC,
    p_root_signature: *mut c_void,
    riid: *const GUID,
    ppv_command_signature: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().CreateCommandSignature)(
                d0.as_raw(),
                p_desc,
                p_root_signature,
                riid,
                ppv_command_signature,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_get_resource_tiling(
    this: *mut c_void,
    p_tiled_resource: *mut c_void,
    p_num_tiles_for_entire_resource: *mut u32,
    p_packed_mip_desc: *mut D3D12_PACKED_MIP_INFO,
    p_standard_tile_shape_for_non_packed_mips: *mut D3D12_TILE_SHAPE,
    p_num_subresource_tilings: *mut u32,
    first_subresource_tiling_to_get: u32,
    p_subresource_tilings_for_non_packed_mips: *mut D3D12_SUBRESOURCE_TILING,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe {
            (d0.vtable().GetResourceTiling)(
                d0.as_raw(),
                p_tiled_resource,
                p_num_tiles_for_entire_resource,
                p_packed_mip_desc,
                p_standard_tile_shape_for_non_packed_mips,
                p_num_subresource_tilings,
                first_subresource_tiling_to_get,
                p_subresource_tilings_for_non_packed_mips,
            )
        };
    }));
}

unsafe extern "system" fn dev_get_adapter_luid(this: *mut c_void, result: *mut LUID) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let d0 = &unsafe { dev_ref(this) }.d0;
        unsafe { (d0.vtable().GetAdapterLuid)(d0.as_raw(), result) };
    }));
}

// --- ID3D12Device1 ---
unsafe extern "system" fn dev_create_pipeline_library(
    this: *mut c_void,
    p_library_blob: *const c_void,
    blob_length: usize,
    riid: *const GUID,
    pp_pipeline_library: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d1) = unsafe { dev_ref(this) }.d1 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d1.vtable().CreatePipelineLibrary)(
                d1.as_raw(),
                p_library_blob,
                blob_length,
                riid,
                pp_pipeline_library,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_set_event_on_multiple_fence_completion(
    this: *mut c_void,
    pp_fences: *const *mut c_void,
    p_fence_values: *const u64,
    num_fences: u32,
    flags: D3D12_MULTIPLE_FENCE_WAIT_FLAGS,
    h_event: HANDLE,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d1) = unsafe { dev_ref(this) }.d1 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d1.vtable().SetEventOnMultipleFenceCompletion)(
                d1.as_raw(),
                pp_fences,
                p_fence_values,
                num_fences,
                flags,
                h_event,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_set_residency_priority(
    this: *mut c_void,
    num_objects: u32,
    pp_objects: *const *mut c_void,
    p_priorities: *const D3D12_RESIDENCY_PRIORITY,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d1) = unsafe { dev_ref(this) }.d1 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d1.vtable().SetResidencyPriority)(d1.as_raw(), num_objects, pp_objects, p_priorities)
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

// --- ID3D12Device2 ---
unsafe extern "system" fn dev_create_pipeline_state(
    this: *mut c_void,
    p_desc: *const D3D12_PIPELINE_STATE_STREAM_DESC,
    riid: *const GUID,
    pp_pipeline_state: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d2) = unsafe { dev_ref(this) }.d2 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d2.vtable().CreatePipelineState)(d2.as_raw(), p_desc, riid, pp_pipeline_state)
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

// --- ID3D12Device3 ---
unsafe extern "system" fn dev_open_existing_heap_from_address(
    this: *mut c_void,
    p_address: *const c_void,
    riid: *const GUID,
    ppv_heap: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d3) = unsafe { dev_ref(this) }.d3 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d3.vtable().OpenExistingHeapFromAddress)(d3.as_raw(), p_address, riid, ppv_heap)
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_open_existing_heap_from_file_mapping(
    this: *mut c_void,
    h_file_mapping: HANDLE,
    riid: *const GUID,
    ppv_heap: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d3) = unsafe { dev_ref(this) }.d3 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d3.vtable().OpenExistingHeapFromFileMapping)(
                d3.as_raw(),
                h_file_mapping,
                riid,
                ppv_heap,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_enqueue_make_resident(
    this: *mut c_void,
    flags: D3D12_RESIDENCY_FLAGS,
    num_objects: u32,
    pp_objects: *const *mut c_void,
    p_fence_to_signal: *mut c_void,
    fence_value_to_signal: u64,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d3) = unsafe { dev_ref(this) }.d3 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d3.vtable().EnqueueMakeResident)(
                d3.as_raw(),
                flags,
                num_objects,
                pp_objects,
                p_fence_to_signal,
                fence_value_to_signal,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

// --- ID3D12Device4 ---
unsafe extern "system" fn dev_create_command_list1(
    this: *mut c_void,
    node_mask: u32,
    list_type: D3D12_COMMAND_LIST_TYPE,
    flags: D3D12_COMMAND_LIST_FLAGS,
    riid: *const GUID,
    pp_command_list: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d4) = unsafe { dev_ref(this) }.d4 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d4.vtable().CreateCommandList1)(
                d4.as_raw(),
                node_mask,
                list_type,
                flags,
                riid,
                pp_command_list,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_protected_resource_session(
    this: *mut c_void,
    p_desc: *const D3D12_PROTECTED_RESOURCE_SESSION_DESC,
    riid: *const GUID,
    pp_session: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d4) = unsafe { dev_ref(this) }.d4 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d4.vtable().CreateProtectedResourceSession)(d4.as_raw(), p_desc, riid, pp_session)
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_committed_resource1(
    this: *mut c_void,
    p_heap_properties: *const D3D12_HEAP_PROPERTIES,
    heap_flags: D3D12_HEAP_FLAGS,
    p_desc: *const D3D12_RESOURCE_DESC,
    initial_resource_state: D3D12_RESOURCE_STATES,
    p_optimized_clear_value: *const D3D12_CLEAR_VALUE,
    p_protected_session: *mut c_void,
    riid_resource: *const GUID,
    ppv_resource: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() {
        return E_POINTER;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let dev = unsafe { dev_ref(this) };
        let Some(ref d4) = dev.d4 else {
            return E_NOINTERFACE;
        };

        let should_track = !ppv_resource.is_null()
            && !p_heap_properties.is_null()
            && !p_desc.is_null()
            && is_local_vram_heap(unsafe { &*p_heap_properties });

        let reservation = if should_track {
            let props = unsafe { &*p_heap_properties };
            let size = unsafe { dev.alloc_size_desc(props.VisibleNodeMask, p_desc) };
            if is_valid_tracked_size(size) {
                match vram_limiter::reserve(size) {
                    Ok(res) => Some(res),
                    Err(oom) => {
                        unsafe { *ppv_resource = core::ptr::null_mut() };
                        return oom;
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let hr = unsafe {
            (d4.vtable().CreateCommittedResource1)(
                d4.as_raw(),
                p_heap_properties,
                heap_flags,
                p_desc,
                initial_resource_state,
                p_optimized_clear_value,
                p_protected_session,
                riid_resource,
                ppv_resource,
            )
        };

        if let Some(res) = reservation {
            if hr.is_ok() && !ppv_resource.is_null() {
                unsafe { attach_vram_token("CreateCommittedResource1", *ppv_resource, res) };
            } else {
                res.cancel();
            }
        }
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_heap1(
    this: *mut c_void,
    p_desc: *const D3D12_HEAP_DESC,
    p_protected_session: *mut c_void,
    riid: *const GUID,
    ppv_heap: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() {
        return E_POINTER;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let dev = unsafe { dev_ref(this) };
        let Some(ref d4) = dev.d4 else {
            return E_NOINTERFACE;
        };

        let reservation = if !ppv_heap.is_null() && !p_desc.is_null() {
            let desc = unsafe { &*p_desc };
            if is_local_vram_heap(&desc.Properties) && is_valid_tracked_size(desc.SizeInBytes) {
                match vram_limiter::reserve(desc.SizeInBytes) {
                    Ok(res) => Some(res),
                    Err(oom) => {
                        unsafe { *ppv_heap = core::ptr::null_mut() };
                        return oom;
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let hr = unsafe {
            (d4.vtable().CreateHeap1)(d4.as_raw(), p_desc, p_protected_session, riid, ppv_heap)
        };

        if let Some(res) = reservation {
            if hr.is_ok() && !ppv_heap.is_null() {
                unsafe { attach_vram_token("CreateHeap1", *ppv_heap, res) };
            } else {
                res.cancel();
            }
        }
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_reserved_resource1(
    this: *mut c_void,
    p_desc: *const D3D12_RESOURCE_DESC,
    initial_state: D3D12_RESOURCE_STATES,
    p_optimized_clear_value: *const D3D12_CLEAR_VALUE,
    p_protected_session: *mut c_void,
    riid: *const GUID,
    ppv_resource: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d4) = unsafe { dev_ref(this) }.d4 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d4.vtable().CreateReservedResource1)(
                d4.as_raw(),
                p_desc,
                initial_state,
                p_optimized_clear_value,
                p_protected_session,
                riid,
                ppv_resource,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_get_resource_allocation_info1(
    this: *mut c_void,
    result: *mut D3D12_RESOURCE_ALLOCATION_INFO,
    visible_mask: u32,
    num_resource_descs: u32,
    p_resource_descs: *const D3D12_RESOURCE_DESC,
    p_resource_allocation_info1: *mut D3D12_RESOURCE_ALLOCATION_INFO1,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(ref d4) = unsafe { dev_ref(this) }.d4 {
            unsafe {
                (d4.vtable().GetResourceAllocationInfo1)(
                    d4.as_raw(),
                    result,
                    visible_mask,
                    num_resource_descs,
                    p_resource_descs,
                    p_resource_allocation_info1,
                )
            };
        }
    }));
}

// --- ID3D12Device5 ---
unsafe extern "system" fn dev_create_lifetime_tracker(
    this: *mut c_void,
    p_owner: *mut c_void,
    riid: *const GUID,
    ppv_tracker: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d5) = unsafe { dev_ref(this) }.d5 else {
            return E_NOINTERFACE;
        };
        unsafe { (d5.vtable().CreateLifetimeTracker)(d5.as_raw(), p_owner, riid, ppv_tracker) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_remove_device(this: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(ref d5) = unsafe { dev_ref(this) }.d5 {
            unsafe { (d5.vtable().RemoveDevice)(d5.as_raw()) };
        }
    }));
}

unsafe extern "system" fn dev_enumerate_meta_commands(
    this: *mut c_void,
    p_num_meta_commands: *mut u32,
    p_descs: *mut D3D12_META_COMMAND_DESC,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d5) = unsafe { dev_ref(this) }.d5 else {
            return E_NOINTERFACE;
        };
        unsafe { (d5.vtable().EnumerateMetaCommands)(d5.as_raw(), p_num_meta_commands, p_descs) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_enumerate_meta_command_parameters(
    this: *mut c_void,
    command_id: *const GUID,
    stage: D3D12_META_COMMAND_PARAMETER_STAGE,
    p_total_structure_size_in_bytes: *mut u32,
    p_parameter_count: *mut u32,
    p_parameter_descs: *mut D3D12_META_COMMAND_PARAMETER_DESC,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d5) = unsafe { dev_ref(this) }.d5 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d5.vtable().EnumerateMetaCommandParameters)(
                d5.as_raw(),
                command_id,
                stage,
                p_total_structure_size_in_bytes,
                p_parameter_count,
                p_parameter_descs,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_meta_command(
    this: *mut c_void,
    command_id: *const GUID,
    node_mask: u32,
    p_creation_parameters_data: *const c_void,
    creation_parameters_data_size_in_bytes: usize,
    riid: *const GUID,
    pp_meta_command: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d5) = unsafe { dev_ref(this) }.d5 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d5.vtable().CreateMetaCommand)(
                d5.as_raw(),
                command_id,
                node_mask,
                p_creation_parameters_data,
                creation_parameters_data_size_in_bytes,
                riid,
                pp_meta_command,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_state_object(
    this: *mut c_void,
    p_desc: *const D3D12_STATE_OBJECT_DESC,
    riid: *const GUID,
    pp_state_object: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d5) = unsafe { dev_ref(this) }.d5 else {
            return E_NOINTERFACE;
        };
        unsafe { (d5.vtable().CreateStateObject)(d5.as_raw(), p_desc, riid, pp_state_object) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_get_rt_prebuild_info(
    this: *mut c_void,
    p_desc: *const D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
    p_info: *mut D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(ref d5) = unsafe { dev_ref(this) }.d5 {
            unsafe {
                (d5.vtable().GetRaytracingAccelerationStructurePrebuildInfo)(
                    d5.as_raw(),
                    p_desc,
                    p_info,
                )
            };
        }
    }));
}

unsafe extern "system" fn dev_check_driver_matching_identifier(
    this: *mut c_void,
    serialized_data_type: D3D12_SERIALIZED_DATA_TYPE,
    p_identifier_to_check: *const D3D12_SERIALIZED_DATA_DRIVER_MATCHING_IDENTIFIER,
) -> D3D12_DRIVER_MATCHING_IDENTIFIER_STATUS {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d5) = unsafe { dev_ref(this) }.d5 else {
            return D3D12_DRIVER_MATCHING_IDENTIFIER_STATUS(0);
        };
        unsafe {
            (d5.vtable().CheckDriverMatchingIdentifier)(
                d5.as_raw(),
                serialized_data_type,
                p_identifier_to_check,
            )
        }
    }))
    .unwrap_or(D3D12_DRIVER_MATCHING_IDENTIFIER_STATUS(0))
}

// --- ID3D12Device6 ---
unsafe extern "system" fn dev_set_background_processing_mode(
    this: *mut c_void,
    mode: D3D12_BACKGROUND_PROCESSING_MODE,
    measurements_action: D3D12_MEASUREMENTS_ACTION,
    h_event_to_signal_upon_completion: HANDLE,
    pb_further_measurements_desired: *mut BOOL,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d6) = unsafe { dev_ref(this) }.d6 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d6.vtable().SetBackgroundProcessingMode)(
                d6.as_raw(),
                mode,
                measurements_action,
                h_event_to_signal_upon_completion,
                pb_further_measurements_desired,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

// --- ID3D12Device7 ---
unsafe extern "system" fn dev_add_to_state_object(
    this: *mut c_void,
    p_addition: *const D3D12_STATE_OBJECT_DESC,
    p_state_object_to_grow_from: *mut c_void,
    riid: *const GUID,
    pp_new_state_object: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d7) = unsafe { dev_ref(this) }.d7 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d7.vtable().AddToStateObject)(
                d7.as_raw(),
                p_addition,
                p_state_object_to_grow_from,
                riid,
                pp_new_state_object,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_protected_resource_session1(
    this: *mut c_void,
    p_desc: *const D3D12_PROTECTED_RESOURCE_SESSION_DESC1,
    riid: *const GUID,
    pp_session: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d7) = unsafe { dev_ref(this) }.d7 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d7.vtable().CreateProtectedResourceSession1)(d7.as_raw(), p_desc, riid, pp_session)
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

// --- ID3D12Device8 ---
unsafe extern "system" fn dev_get_resource_allocation_info2(
    this: *mut c_void,
    result: *mut D3D12_RESOURCE_ALLOCATION_INFO,
    visible_mask: u32,
    num_resource_descs: u32,
    p_resource_descs: *const D3D12_RESOURCE_DESC1,
    p_resource_allocation_info1: *mut D3D12_RESOURCE_ALLOCATION_INFO1,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(ref d8) = unsafe { dev_ref(this) }.d8 {
            unsafe {
                (d8.vtable().GetResourceAllocationInfo2)(
                    d8.as_raw(),
                    result,
                    visible_mask,
                    num_resource_descs,
                    p_resource_descs,
                    p_resource_allocation_info1,
                )
            };
        }
    }));
}

unsafe extern "system" fn dev_create_committed_resource2(
    this: *mut c_void,
    p_heap_properties: *const D3D12_HEAP_PROPERTIES,
    heap_flags: D3D12_HEAP_FLAGS,
    p_desc: *const D3D12_RESOURCE_DESC1,
    initial_resource_state: D3D12_RESOURCE_STATES,
    p_optimized_clear_value: *const D3D12_CLEAR_VALUE,
    p_protected_session: *mut c_void,
    riid_resource: *const GUID,
    ppv_resource: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() {
        return E_POINTER;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let dev = unsafe { dev_ref(this) };
        let Some(ref d8) = dev.d8 else {
            return E_NOINTERFACE;
        };

        let should_track = !ppv_resource.is_null()
            && !p_heap_properties.is_null()
            && !p_desc.is_null()
            && is_local_vram_heap(unsafe { &*p_heap_properties });

        let reservation = if should_track {
            let props = unsafe { &*p_heap_properties };
            let size = unsafe { dev.alloc_size_desc1(props.VisibleNodeMask, p_desc) };
            if is_valid_tracked_size(size) {
                match vram_limiter::reserve(size) {
                    Ok(res) => Some(res),
                    Err(oom) => {
                        unsafe { *ppv_resource = core::ptr::null_mut() };
                        return oom;
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let hr = unsafe {
            (d8.vtable().CreateCommittedResource2)(
                d8.as_raw(),
                p_heap_properties,
                heap_flags,
                p_desc,
                initial_resource_state,
                p_optimized_clear_value,
                p_protected_session,
                riid_resource,
                ppv_resource,
            )
        };

        if let Some(res) = reservation {
            if hr.is_ok() && !ppv_resource.is_null() {
                unsafe { attach_vram_token("CreateCommittedResource2", *ppv_resource, res) };
            } else {
                res.cancel();
            }
        }
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_placed_resource1(
    this: *mut c_void,
    p_heap: *mut c_void,
    heap_offset: u64,
    p_desc: *const D3D12_RESOURCE_DESC1,
    initial_state: D3D12_RESOURCE_STATES,
    p_optimized_clear_value: *const D3D12_CLEAR_VALUE,
    riid: *const GUID,
    ppv_resource: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d8) = unsafe { dev_ref(this) }.d8 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d8.vtable().CreatePlacedResource1)(
                d8.as_raw(),
                p_heap,
                heap_offset,
                p_desc,
                initial_state,
                p_optimized_clear_value,
                riid,
                ppv_resource,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_sampler_feedback_uav(
    this: *mut c_void,
    p_targeted_resource: *mut c_void,
    p_feedback_resource: *mut c_void,
    dest_descriptor: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(ref d8) = unsafe { dev_ref(this) }.d8 {
            unsafe {
                (d8.vtable().CreateSamplerFeedbackUnorderedAccessView)(
                    d8.as_raw(),
                    p_targeted_resource,
                    p_feedback_resource,
                    dest_descriptor,
                )
            };
        }
    }));
}

unsafe extern "system" fn dev_get_copyable_footprints1(
    this: *mut c_void,
    p_resource_desc: *const D3D12_RESOURCE_DESC1,
    first_subresource: u32,
    num_subresources: u32,
    base_offset: u64,
    p_layouts: *mut D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    p_num_rows: *mut u32,
    p_row_size_in_bytes: *mut u64,
    p_total_bytes: *mut u64,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(ref d8) = unsafe { dev_ref(this) }.d8 {
            unsafe {
                (d8.vtable().GetCopyableFootprints1)(
                    d8.as_raw(),
                    p_resource_desc,
                    first_subresource,
                    num_subresources,
                    base_offset,
                    p_layouts,
                    p_num_rows,
                    p_row_size_in_bytes,
                    p_total_bytes,
                )
            };
        }
    }));
}

// --- ID3D12Device9 ---
unsafe extern "system" fn dev_create_shader_cache_session(
    this: *mut c_void,
    p_desc: *const D3D12_SHADER_CACHE_SESSION_DESC,
    riid: *const GUID,
    ppv_session: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d9) = unsafe { dev_ref(this) }.d9 else {
            return E_NOINTERFACE;
        };
        unsafe { (d9.vtable().CreateShaderCacheSession)(d9.as_raw(), p_desc, riid, ppv_session) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_shader_cache_control(
    this: *mut c_void,
    kinds: D3D12_SHADER_CACHE_KIND_FLAGS,
    control: D3D12_SHADER_CACHE_CONTROL_FLAGS,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d9) = unsafe { dev_ref(this) }.d9 else {
            return E_NOINTERFACE;
        };
        unsafe { (d9.vtable().ShaderCacheControl)(d9.as_raw(), kinds, control) }
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe extern "system" fn dev_create_command_queue1(
    this: *mut c_void,
    p_desc: *const D3D12_COMMAND_QUEUE_DESC,
    creator_id: *const GUID,
    riid: *const GUID,
    pp_command_queue: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d9) = unsafe { dev_ref(this) }.d9 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d9.vtable().CreateCommandQueue1)(
                d9.as_raw(),
                p_desc,
                creator_id,
                riid,
                pp_command_queue,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

// --- ID3D12Device10 ---
#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn dev_create_committed_resource3(
    this: *mut c_void,
    p_heap_properties: *const D3D12_HEAP_PROPERTIES,
    heap_flags: D3D12_HEAP_FLAGS,
    p_desc: *const D3D12_RESOURCE_DESC1,
    initial_layout: D3D12_BARRIER_LAYOUT,
    p_optimized_clear_value: *const D3D12_CLEAR_VALUE,
    p_protected_session: *mut c_void,
    num_castable_formats: u32,
    p_castable_formats: *const DXGI_FORMAT,
    riid_resource: *const GUID,
    ppv_resource: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() {
        return E_POINTER;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let dev = unsafe { dev_ref(this) };
        let Some(ref d10) = dev.d10 else {
            return E_NOINTERFACE;
        };

        let should_track = !ppv_resource.is_null()
            && !p_heap_properties.is_null()
            && !p_desc.is_null()
            && is_local_vram_heap(unsafe { &*p_heap_properties });

        let reservation = if should_track {
            let props = unsafe { &*p_heap_properties };
            let size = unsafe {
                dev.alloc_size_desc1_castable(
                    props.VisibleNodeMask,
                    p_desc,
                    num_castable_formats,
                    p_castable_formats,
                )
            };
            if is_valid_tracked_size(size) {
                match vram_limiter::reserve(size) {
                    Ok(res) => Some(res),
                    Err(oom) => {
                        unsafe { *ppv_resource = core::ptr::null_mut() };
                        return oom;
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let hr = unsafe {
            (d10.vtable().CreateCommittedResource3)(
                d10.as_raw(),
                p_heap_properties,
                heap_flags,
                p_desc,
                initial_layout,
                p_optimized_clear_value,
                p_protected_session,
                num_castable_formats,
                p_castable_formats,
                riid_resource,
                ppv_resource,
            )
        };

        if let Some(res) = reservation {
            if hr.is_ok() && !ppv_resource.is_null() {
                unsafe { attach_vram_token("CreateCommittedResource3", *ppv_resource, res) };
            } else {
                res.cancel();
            }
        }
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn dev_create_placed_resource2(
    this: *mut c_void,
    p_heap: *mut c_void,
    heap_offset: u64,
    p_desc: *const D3D12_RESOURCE_DESC1,
    initial_layout: D3D12_BARRIER_LAYOUT,
    p_optimized_clear_value: *const D3D12_CLEAR_VALUE,
    num_castable_formats: u32,
    p_castable_formats: *const DXGI_FORMAT,
    riid: *const GUID,
    ppv_resource: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d10) = unsafe { dev_ref(this) }.d10 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d10.vtable().CreatePlacedResource2)(
                d10.as_raw(),
                p_heap,
                heap_offset,
                p_desc,
                initial_layout,
                p_optimized_clear_value,
                num_castable_formats,
                p_castable_formats,
                riid,
                ppv_resource,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn dev_create_reserved_resource2(
    this: *mut c_void,
    p_desc: *const D3D12_RESOURCE_DESC,
    initial_layout: D3D12_BARRIER_LAYOUT,
    p_optimized_clear_value: *const D3D12_CLEAR_VALUE,
    p_protected_session: *mut c_void,
    num_castable_formats: u32,
    p_castable_formats: *const DXGI_FORMAT,
    riid: *const GUID,
    ppv_resource: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ref d10) = unsafe { dev_ref(this) }.d10 else {
            return E_NOINTERFACE;
        };
        unsafe {
            (d10.vtable().CreateReservedResource2)(
                d10.as_raw(),
                p_desc,
                initial_layout,
                p_optimized_clear_value,
                p_protected_session,
                num_castable_formats,
                p_castable_formats,
                riid,
                ppv_resource,
            )
        }
    }))
    .unwrap_or(HR_E_FAIL)
}

static DEVICE_VTBL: ID3D12Device10_Vtbl = ID3D12Device10_Vtbl {
    base__: ID3D12Device9_Vtbl {
        base__: ID3D12Device8_Vtbl {
            base__: ID3D12Device7_Vtbl {
                base__: ID3D12Device6_Vtbl {
                    base__: ID3D12Device5_Vtbl {
                        base__: ID3D12Device4_Vtbl {
                            base__: ID3D12Device3_Vtbl {
                                base__: ID3D12Device2_Vtbl {
                                    base__: ID3D12Device1_Vtbl {
                                        base__: ID3D12Device_Vtbl {
                                            base__: ID3D12Object_Vtbl {
                                                base__: IUnknown_Vtbl {
                                                    QueryInterface: dev_query_interface,
                                                    AddRef: dev_add_ref,
                                                    Release: dev_release,
                                                },
                                                GetPrivateData: dev_get_private_data,
                                                SetPrivateData: dev_set_private_data,
                                                SetPrivateDataInterface:
                                                    dev_set_private_data_interface,
                                                SetName: dev_set_name,
                                            },
                                            GetNodeCount: dev_get_node_count,
                                            CreateCommandQueue: dev_create_command_queue,
                                            CreateCommandAllocator: dev_create_command_allocator,
                                            CreateGraphicsPipelineState:
                                                dev_create_graphics_pipeline_state,
                                            CreateComputePipelineState:
                                                dev_create_compute_pipeline_state,
                                            CreateCommandList: dev_create_command_list,
                                            CheckFeatureSupport: dev_check_feature_support,
                                            CreateDescriptorHeap: dev_create_descriptor_heap,
                                            GetDescriptorHandleIncrementSize:
                                                dev_get_descriptor_handle_increment_size,
                                            CreateRootSignature: dev_create_root_signature,
                                            CreateConstantBufferView: dev_create_cbv,
                                            CreateShaderResourceView: dev_create_srv,
                                            CreateUnorderedAccessView: dev_create_uav,
                                            CreateRenderTargetView: dev_create_rtv,
                                            CreateDepthStencilView: dev_create_dsv,
                                            CreateSampler: dev_create_sampler,
                                            CopyDescriptors: dev_copy_descriptors,
                                            CopyDescriptorsSimple: dev_copy_descriptors_simple,
                                            GetResourceAllocationInfo:
                                                dev_get_resource_allocation_info,
                                            GetCustomHeapProperties: dev_get_custom_heap_properties,
                                            CreateCommittedResource: dev_create_committed_resource,
                                            CreateHeap: dev_create_heap,
                                            CreatePlacedResource: dev_create_placed_resource,
                                            CreateReservedResource: dev_create_reserved_resource,
                                            CreateSharedHandle: dev_create_shared_handle,
                                            OpenSharedHandle: dev_open_shared_handle,
                                            OpenSharedHandleByName: dev_open_shared_handle_by_name,
                                            MakeResident: dev_make_resident,
                                            Evict: dev_evict,
                                            CreateFence: dev_create_fence,
                                            GetDeviceRemovedReason: dev_get_device_removed_reason,
                                            GetCopyableFootprints: dev_get_copyable_footprints,
                                            CreateQueryHeap: dev_create_query_heap,
                                            SetStablePowerState: dev_set_stable_power_state,
                                            CreateCommandSignature: dev_create_command_signature,
                                            GetResourceTiling: dev_get_resource_tiling,
                                            GetAdapterLuid: dev_get_adapter_luid,
                                        },
                                        CreatePipelineLibrary: dev_create_pipeline_library,
                                        SetEventOnMultipleFenceCompletion:
                                            dev_set_event_on_multiple_fence_completion,
                                        SetResidencyPriority: dev_set_residency_priority,
                                    },
                                    CreatePipelineState: dev_create_pipeline_state,
                                },
                                OpenExistingHeapFromAddress: dev_open_existing_heap_from_address,
                                OpenExistingHeapFromFileMapping:
                                    dev_open_existing_heap_from_file_mapping,
                                EnqueueMakeResident: dev_enqueue_make_resident,
                            },
                            CreateCommandList1: dev_create_command_list1,
                            CreateProtectedResourceSession: dev_create_protected_resource_session,
                            CreateCommittedResource1: dev_create_committed_resource1,
                            CreateHeap1: dev_create_heap1,
                            CreateReservedResource1: dev_create_reserved_resource1,
                            GetResourceAllocationInfo1: dev_get_resource_allocation_info1,
                        },
                        CreateLifetimeTracker: dev_create_lifetime_tracker,
                        RemoveDevice: dev_remove_device,
                        EnumerateMetaCommands: dev_enumerate_meta_commands,
                        EnumerateMetaCommandParameters: dev_enumerate_meta_command_parameters,
                        CreateMetaCommand: dev_create_meta_command,
                        CreateStateObject: dev_create_state_object,
                        GetRaytracingAccelerationStructurePrebuildInfo: dev_get_rt_prebuild_info,
                        CheckDriverMatchingIdentifier: dev_check_driver_matching_identifier,
                    },
                    SetBackgroundProcessingMode: dev_set_background_processing_mode,
                },
                AddToStateObject: dev_add_to_state_object,
                CreateProtectedResourceSession1: dev_create_protected_resource_session1,
            },
            GetResourceAllocationInfo2: dev_get_resource_allocation_info2,
            CreateCommittedResource2: dev_create_committed_resource2,
            CreatePlacedResource1: dev_create_placed_resource1,
            CreateSamplerFeedbackUnorderedAccessView: dev_create_sampler_feedback_uav,
            GetCopyableFootprints1: dev_get_copyable_footprints1,
        },
        CreateShaderCacheSession: dev_create_shader_cache_session,
        ShaderCacheControl: dev_shader_cache_control,
        CreateCommandQueue1: dev_create_command_queue1,
    },
    CreateCommittedResource3: dev_create_committed_resource3,
    CreatePlacedResource2: dev_create_placed_resource2,
    CreateReservedResource2: dev_create_reserved_resource2,
};

// ============================================================================
// Hooked D3D12CreateDevice & GetProcAddress entry points
// ============================================================================

fn d3d12_module_utf16() -> &'static [u16] {
    static NAME: &[u16] = &[
        b'd' as u16,
        b'3' as u16,
        b'd' as u16,
        b'1' as u16,
        b'2' as u16,
        b'.' as u16,
        b'd' as u16,
        b'l' as u16,
        b'l' as u16,
        0,
    ];
    NAME
}

fn kernel32_module_utf16() -> &'static [u16] {
    static NAME: &[u16] = &[
        b'k' as u16,
        b'e' as u16,
        b'r' as u16,
        b'n' as u16,
        b'e' as u16,
        b'l' as u16,
        b'3' as u16,
        b'2' as u16,
        b'.' as u16,
        b'd' as u16,
        b'l' as u16,
        b'l' as u16,
        0,
    ];
    NAME
}

fn resolve_real_d3d12_create_device(h_d3d12: HMODULE) -> Option<FnD3D12CreateDevice> {
    let cached = REAL_D3D12_CREATE_DEVICE.load(Ordering::Acquire);
    if !cached.is_null() {
        return Some(unsafe { core::mem::transmute::<*mut c_void, FnD3D12CreateDevice>(cached) });
    }
    let module = if !h_d3d12.is_invalid() {
        h_d3d12
    } else {
        unsafe { GetModuleHandleW(PCWSTR(d3d12_module_utf16().as_ptr())) }.ok()?
    };
    let proc = unsafe { GetProcAddress(module, PCSTR(b"D3D12CreateDevice\0".as_ptr())) }?;
    let raw = proc as *const () as *mut c_void;
    REAL_D3D12_CREATE_DEVICE.store(raw, Ordering::Release);
    Some(unsafe { core::mem::transmute::<*mut c_void, FnD3D12CreateDevice>(raw) })
}

unsafe extern "system" fn hooked_d3d12_create_device(
    p_adapter: *mut c_void,
    minimum_feature_level: D3D_FEATURE_LEVEL,
    riid: *const GUID,
    pp_device: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(real_fn) = resolve_real_d3d12_create_device(HMODULE::default()) else {
            logger::warn("D3D12CreateDevice: failed to resolve real d3d12.dll!D3D12CreateDevice");
            return HR_E_FAIL;
        };

        // CRITICAL: unwrap SpoofedDxgiAdapter back to the authentic IDXGIAdapter before
        // entering d3d12.dll / driver code so nvwgf2umx.dll never sees our wrapper pointer.
        let unwrapped_opt = crate::dxgi_hooks::unwrap_adapter_raw(p_adapter);
        let real_adapter = unwrapped_opt.unwrap_or(p_adapter);
        if let Some(real_ptr) = unwrapped_opt {
            logger::info(&format!(
                "D3D12CreateDevice: unwrapped SpoofedDxgiAdapter (0x{:X}) -> real IDXGIAdapter (0x{:X}), min_fl=0x{:X}",
                p_adapter as usize, real_ptr as usize, minimum_feature_level.0
            ));
        } else {
            logger::debug(&format!(
                "D3D12CreateDevice: adapter=0x{:X} (unwrapped/default), min_fl=0x{:X}",
                p_adapter as usize, minimum_feature_level.0
            ));
        }

        let hr = unsafe { real_fn(real_adapter, minimum_feature_level, riid, pp_device) };
        if hr.is_err() || pp_device.is_null() || riid.is_null() {
            return hr;
        }
        let raw_dev = unsafe { *pp_device };
        if raw_dev.is_null() || !config::get().emulation.enabled {
            return hr;
        }
        let req = unsafe { *riid };
        unsafe {
            *pp_device = SpoofedD3D12Device::maybe_wrap_owned("D3D12CreateDevice", raw_dev, &req);
        }
        hr
    }))
    .unwrap_or(HR_E_FAIL)
}

unsafe fn call_real_get_proc_address(
    h_module: HMODULE,
    lp_proc_name: *const c_char,
) -> FARPROC {
    let real_ptr = REAL_GET_PROC_ADDRESS.load(Ordering::Acquire);
    if !real_ptr.is_null() {
        let real_fn = unsafe { core::mem::transmute::<*mut c_void, FnGetProcAddress>(real_ptr) };
        unsafe { real_fn(h_module, lp_proc_name) }
    } else {
        // Fallback through our own unpatched IAT entry.
        unsafe { GetProcAddress(h_module, PCSTR(lp_proc_name as *const u8)) }
    }
}

unsafe extern "system" fn hooked_get_proc_address(
    h_module: HMODULE,
    lp_proc_name: *const c_char,
) -> FARPROC {
    // Guard against integer ordinals (HIWORD == 0) before treating as a C string.
    if !h_module.is_invalid() && (lp_proc_name as usize) > 0xFFFF {
        let matched = catch_unwind(AssertUnwindSafe(|| {
            let name = unsafe { CStr::from_ptr(lp_proc_name) };
            if name.to_bytes() != b"D3D12CreateDevice" {
                return false;
            }
            let Ok(h_d3d12) = (unsafe { GetModuleHandleW(PCWSTR(d3d12_module_utf16().as_ptr())) })
            else {
                return false;
            };
            h_module.0 == h_d3d12.0
        }))
        .unwrap_or(false);

        if matched {
            if let Some(real_target) = unsafe { call_real_get_proc_address(h_module, lp_proc_name) } {
                REAL_D3D12_CREATE_DEVICE
                    .store(real_target as *const () as *mut c_void, Ordering::Release);
            }
            logger::info("GetProcAddress(d3d12.dll, \"D3D12CreateDevice\") intercepted");
            return Some(unsafe {
                core::mem::transmute::<FnD3D12CreateDevice, unsafe extern "system" fn() -> isize>(
                    hooked_d3d12_create_device,
                )
            });
        }
    }

    unsafe { call_real_get_proc_address(h_module, lp_proc_name) }
}

// ============================================================================
// Pure-Rust PE32+ x64 IAT hooker (zero external crates)
// ============================================================================

const IMAGE_DOS_SIGNATURE: u16 = 0x5A4D; // "MZ"
const IMAGE_NT_SIGNATURE: u32 = 0x0000_4550; // "PE\0\0"
const IMAGE_NT_OPTIONAL_HDR64_MAGIC: u16 = 0x020B;
const IMAGE_DIRECTORY_ENTRY_IMPORT: usize = 1;
const IMAGE_ORDINAL_FLAG64: u64 = 1u64 << 63;

#[repr(C)]
#[derive(Clone, Copy)]
struct ImageDosHeader {
    e_magic: u16,
    _pad: [u8; 58],
    e_lfanew: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ImageFileHeader {
    _machine: u16,
    _number_of_sections: u16,
    _time_date_stamp: u32,
    _ptr_sym: u32,
    _num_sym: u32,
    size_of_optional_header: u16,
    _characteristics: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ImageDataDirectory {
    virtual_address: u32,
    size: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ImageImportDescriptor {
    original_first_thunk: u32,
    _time_date_stamp: u32,
    _forwarder_chain: u32,
    name: u32,
    first_thunk: u32,
}

fn is_readable_protect(p: PAGE_PROTECTION_FLAGS) -> bool {
    matches!(
        p,
        PAGE_READONLY
            | PAGE_READWRITE
            | PAGE_WRITECOPY
            | PAGE_EXECUTE_READ
            | PAGE_EXECUTE_READWRITE
            | PAGE_EXECUTE_WRITECOPY
    )
}

unsafe fn range_is_readable(addr: usize, len: usize) -> bool {
    if addr == 0 || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut cur = addr;
    while cur < end {
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        let queried = unsafe {
            VirtualQuery(
                Some(cur as *const c_void),
                &mut mbi,
                core::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if queried == 0 || mbi.State != MEM_COMMIT || !is_readable_protect(mbi.Protect) {
            return false;
        }
        let region_end = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
        if region_end <= cur {
            return false;
        }
        cur = region_end;
    }
    true
}

unsafe fn write_iat_slot(slot: *mut usize, new_value: usize) -> bool {
    let mut old_prot = PAGE_PROTECTION_FLAGS(0);
    let ok = unsafe {
        VirtualProtect(
            slot as *const c_void,
            core::mem::size_of::<usize>(),
            PAGE_READWRITE,
            &mut old_prot,
        )
    };
    if ok.is_err() {
        return false;
    }
    unsafe { core::ptr::write_volatile(slot, new_value) };
    let mut unused = PAGE_PROTECTION_FLAGS(0);
    let _ = unsafe {
        VirtualProtect(
            slot as *const c_void,
            core::mem::size_of::<usize>(),
            old_prot,
            &mut unused,
        )
    };
    true
}

fn should_skip_module(module: HMODULE) -> bool {
    let self_mod = crate::current_module();
    if !self_mod.is_invalid() && module.0 == self_mod.0 {
        return true;
    }

    let mut buf = [0u16; 260];
    let len = unsafe { GetModuleFileNameW(Some(module), &mut buf) } as usize;
    if len == 0 {
        return true;
    }
    let full = String::from_utf16_lossy(&buf[..len.min(buf.len())]).to_ascii_lowercase();
    let file_name = full.rsplit('\\').next().unwrap_or(full.as_str());
    matches!(
        file_name,
        "ntdll.dll"
            | "kernel32.dll"
            | "kernelbase.dll"
            | "d3d12.dll"
            | "d3d12core.dll"
            | "dxgi.dll"
    )
}

fn is_kernel_loader_dll(dll_lower: &str) -> bool {
    dll_lower == "kernel32.dll"
        || dll_lower == "kernelbase.dll"
        || dll_lower.starts_with("api-ms-win-core-libraryloader-")
}

unsafe fn read_ascii_lower(ptr: *const u8, max_len: usize) -> Option<String> {
    if !unsafe { range_is_readable(ptr as usize, 1) } {
        return None;
    }
    let mut out = String::new();
    for i in 0..max_len {
        let p = unsafe { ptr.add(i) };
        if !unsafe { range_is_readable(p as usize, 1) } {
            break;
        }
        let b = unsafe { *p };
        if b == 0 {
            return Some(out);
        }
        out.push((b as char).to_ascii_lowercase());
    }
    None
}

unsafe fn patch_module_iat(module: HMODULE) -> (usize, usize) {
    let base = module.0 as usize;
    if base == 0 || !unsafe { range_is_readable(base, core::mem::size_of::<ImageDosHeader>()) } {
        return (0, 0);
    }

    let dos = unsafe { core::ptr::read_unaligned(base as *const ImageDosHeader) };
    if dos.e_magic != IMAGE_DOS_SIGNATURE || dos.e_lfanew <= 0 {
        return (0, 0);
    }

    let nt_addr = base.saturating_add(dos.e_lfanew as usize);
    if !unsafe { range_is_readable(nt_addr, 4 + core::mem::size_of::<ImageFileHeader>() + 128) } {
        return (0, 0);
    }

    let sig = unsafe { core::ptr::read_unaligned(nt_addr as *const u32) };
    if sig != IMAGE_NT_SIGNATURE {
        return (0, 0);
    }

    let opt_addr = nt_addr + 4 + core::mem::size_of::<ImageFileHeader>();
    let magic = unsafe { core::ptr::read_unaligned(opt_addr as *const u16) };
    if magic != IMAGE_NT_OPTIONAL_HDR64_MAGIC {
        return (0, 0);
    }

    // PE32+ OptionalHeader offsets: SizeOfImage at +56, NumberOfRvaAndSizes at +108, DataDirectory at +112.
    let size_of_image = unsafe { core::ptr::read_unaligned((opt_addr + 56) as *const u32) } as usize;
    let num_dirs = unsafe { core::ptr::read_unaligned((opt_addr + 108) as *const u32) } as usize;
    if num_dirs <= IMAGE_DIRECTORY_ENTRY_IMPORT || size_of_image < 4096 {
        return (0, 0);
    }

    let import_dir_addr = opt_addr + 112 + IMAGE_DIRECTORY_ENTRY_IMPORT * core::mem::size_of::<ImageDataDirectory>();
    let import_dir = unsafe { core::ptr::read_unaligned(import_dir_addr as *const ImageDataDirectory) };
    if import_dir.virtual_address == 0 || (import_dir.virtual_address as usize) >= size_of_image {
        return (0, 0);
    }

    let hook_d3d12 = hooked_d3d12_create_device as *const () as usize;
    let hook_gpa = hooked_get_proc_address as *const () as usize;
    let real_d3d12 = REAL_D3D12_CREATE_DEVICE.load(Ordering::Acquire) as usize;
    let real_gpa = REAL_GET_PROC_ADDRESS.load(Ordering::Acquire) as usize;

    let mut d3d12_patched = 0usize;
    let mut gpa_patched = 0usize;

    let mut desc_rva = import_dir.virtual_address as usize;
    let desc_size = core::mem::size_of::<ImageImportDescriptor>();

    loop {
        if desc_rva.saturating_add(desc_size) > size_of_image {
            break;
        }
        let desc_ptr = (base + desc_rva) as *const ImageImportDescriptor;
        if !unsafe { range_is_readable(desc_ptr as usize, desc_size) } {
            break;
        }
        let desc = unsafe { core::ptr::read_unaligned(desc_ptr) };
        if desc.name == 0 && desc.first_thunk == 0 {
            break;
        }

        let name_rva = desc.name as usize;
        let dll_lower = if name_rva > 0 && name_rva < size_of_image {
            unsafe { read_ascii_lower((base + name_rva) as *const u8, 256) }.unwrap_or_default()
        } else {
            String::new()
        };

        let want_d3d12_dll = dll_lower == "d3d12.dll";
        let want_loader_dll = is_kernel_loader_dll(&dll_lower);

        if (want_d3d12_dll || want_loader_dll)
            && desc.first_thunk != 0
            && (desc.first_thunk as usize) < size_of_image
        {
            let oft_rva = if desc.original_first_thunk != 0 {
                desc.original_first_thunk as usize
            } else {
                desc.first_thunk as usize
            };
            let ft_rva = desc.first_thunk as usize;

            let mut idx = 0usize;
            loop {
                let cur_oft = oft_rva.saturating_add(idx * 8);
                let cur_ft = ft_rva.saturating_add(idx * 8);
                if cur_oft.saturating_add(8) > size_of_image
                    || cur_ft.saturating_add(8) > size_of_image
                {
                    break;
                }
                let slot_ptr = (base + cur_ft) as *mut usize;
                let thunk_ptr = (base + cur_oft) as *const u64;
                if !unsafe { range_is_readable(slot_ptr as usize, 8) }
                    || !unsafe { range_is_readable(thunk_ptr as usize, 8) }
                {
                    break;
                }

                let current_fn = unsafe { core::ptr::read_volatile(slot_ptr) };
                if current_fn == 0 {
                    break;
                }
                let orig_thunk = unsafe { core::ptr::read_unaligned(thunk_ptr) };
                let import_name = if orig_thunk != 0 && (orig_thunk & IMAGE_ORDINAL_FLAG64) == 0 {
                    let ibn_rva = orig_thunk as usize;
                    if ibn_rva.saturating_add(2) < size_of_image {
                        // Skip 2-byte IMAGE_IMPORT_BY_NAME.Hint.
                        unsafe { read_ascii_lower((base + ibn_rva + 2) as *const u8, 64) }
                    } else {
                        None
                    }
                } else {
                    None
                };

                if want_d3d12_dll && current_fn != hook_d3d12 {
                    let by_name = import_name.as_deref() == Some("d3d12createdevice");
                    let by_addr = real_d3d12 != 0 && current_fn == real_d3d12;
                    if by_name || by_addr {
                        if real_d3d12 == 0 {
                            REAL_D3D12_CREATE_DEVICE
                                .store(current_fn as *mut c_void, Ordering::Release);
                        }
                        if unsafe { write_iat_slot(slot_ptr, hook_d3d12) } {
                            d3d12_patched += 1;
                        }
                    }
                } else if want_loader_dll && current_fn != hook_gpa {
                    let by_name = import_name.as_deref() == Some("getprocaddress");
                    let by_addr = real_gpa != 0 && current_fn == real_gpa;
                    if by_name || by_addr {
                        if unsafe { write_iat_slot(slot_ptr, hook_gpa) } {
                            gpa_patched += 1;
                        }
                    }
                }

                idx += 1;
            }
        }

        desc_rva = desc_rva.saturating_add(desc_size);
    }

    (d3d12_patched, gpa_patched)
}

/// Idempotently installs PE IAT hooks for `d3d12.dll!D3D12CreateDevice` and
/// `GetProcAddress` across loaded non-system modules in the current process.
/// Safe to invoke lazily on `CreateDXGIFactory*` and `EnumAdapters*` outside `DllMain`.
pub(crate) fn ensure_hooks_installed() {
    if !config::get().emulation.enabled {
        return;
    }

    let _ = catch_unwind(AssertUnwindSafe(|| {
        // Cache real GetProcAddress pointer once before patching any module's IAT.
        if REAL_GET_PROC_ADDRESS.load(Ordering::Acquire).is_null() {
            if let Ok(k32) = unsafe { GetModuleHandleW(PCWSTR(kernel32_module_utf16().as_ptr())) } {
                if let Some(gpa) = unsafe { GetProcAddress(k32, PCSTR(b"GetProcAddress\0".as_ptr())) }
                {
                    REAL_GET_PROC_ADDRESS
                        .store(gpa as *const () as *mut c_void, Ordering::Release);
                }
            }
        }

        // If d3d12.dll is already loaded, cache real D3D12CreateDevice eagerly.
        if REAL_D3D12_CREATE_DEVICE.load(Ordering::Acquire).is_null() {
            if let Ok(d3d12) = unsafe { GetModuleHandleW(PCWSTR(d3d12_module_utf16().as_ptr())) } {
                let _ = resolve_real_d3d12_create_device(d3d12);
            }
        }

        let mut modules = vec![HMODULE::default(); 512];
        let mut needed: u32 = 0;
        let proc = unsafe { GetCurrentProcess() };
        let ok = unsafe {
            EnumProcessModules(
                proc,
                modules.as_mut_ptr(),
                (modules.len() * core::mem::size_of::<HMODULE>()) as u32,
                &mut needed,
            )
        };
        if ok.is_err() {
            return;
        }
        let needed_count = (needed as usize) / core::mem::size_of::<HMODULE>();
        if needed_count > modules.len() {
            modules.resize(needed_count, HMODULE::default());
            if unsafe {
                EnumProcessModules(
                    proc,
                    modules.as_mut_ptr(),
                    (modules.len() * core::mem::size_of::<HMODULE>()) as u32,
                    &mut needed,
                )
            }
            .is_err()
            {
                return;
            }
        }
        let count = ((needed as usize) / core::mem::size_of::<HMODULE>()).min(modules.len());

        let mut patched = patch_registry().lock().unwrap_or_else(|e| e.into_inner());
        let mut total_d3d12 = 0usize;
        let mut total_gpa = 0usize;

        for &module in &modules[..count] {
            if module.is_invalid() || patched.contains(&(module.0 as usize)) {
                continue;
            }
            if should_skip_module(module) {
                patched.insert(module.0 as usize);
                continue;
            }
            let (d, g) = unsafe { patch_module_iat(module) };
            total_d3d12 += d;
            total_gpa += g;
            patched.insert(module.0 as usize);
        }

        drop(patched);
        if total_d3d12 > 0 || total_gpa > 0 {
            logger::info(&format!(
                "D3D12 IAT hooks installed: {total_d3d12} D3D12CreateDevice slot(s), {total_gpa} GetProcAddress slot(s)"
            ));
        }
    }));
}
