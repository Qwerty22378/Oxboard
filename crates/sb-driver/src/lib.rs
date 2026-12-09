#![cfg_attr(not(test), no_std)]

#[cfg(not(test))]
extern crate wdk_panic;

use wdk::{nt_success, println};

#[cfg(not(test))]
use wdk_alloc::WdkAllocator;

#[cfg(not(test))]
#[global_allocator]
static GLOBAL_ALLOCATOR: WdkAllocator = WdkAllocator;

use wdk_sys::{
    call_unsafe_wdf_function_binding,
    NTSTATUS,
    PCUNICODE_STRING,
    PDRIVER_OBJECT,
    PWDFDEVICE_INIT,
    ULONG,
    WDFDEVICE,
    WDFDRIVER,
    WDF_DRIVER_CONFIG,
    WDF_NO_HANDLE,
    WDF_NO_OBJECT_ATTRIBUTES,
};

use crate::root::evt_driver_device_add;

extern crate alloc;

/// Return early from a function returning NTSTATUS if `$status` failed, after printing it.
///   check!("AcxCircuitCreate", unsafe { ... });   // prints the name
///   check!(unsafe { ... });                       // prints file:line
/// Defined before the `mod`s below, so every module can use it.
macro_rules! check {
    ($what:literal, $status:expr) => {{
        let s: ::wdk_sys::NTSTATUS = $status;
        if !::wdk::nt_success(s) {
            ::wdk::println!("soundboard-vad: {} failed {:#010x}", $what, s);
            return s;
        }
    }};
    ($status:expr) => {{
        let s: ::wdk_sys::NTSTATUS = $status;
        if !::wdk::nt_success(s) {
            ::wdk::println!("soundboard-vad: {}:{} failed {:#010x}", file!(), line!(), s);
            return s;
        }
    }};
}

mod acx;
#[macro_use]
mod acx_call;
#[macro_use]
mod wdf_context;
mod endpoint;
mod root;
mod ustr;
mod wdf_init;
mod circuit;
mod stream;
mod ks;
mod clock;
mod loopback;
mod attach;
mod stream_ioctl;
mod ctl_device;
mod control_ioctl;
mod pool;
mod pcm;

pub struct DeviceContext {
    pub circuit: acx::ACXCIRCUIT,
}
wdf_context!(DeviceContext);

/// Read by acxstub.lib at load time: the oldest ACX 1.x minor version this
/// driver accepts. In C, acx.h defines this; bindgen only emits an extern.
#[unsafe(no_mangle)]
pub static AcxMinimumVersionRequired: wdk_sys::ULONG = 1;


/// Driver entry point, called once by the I/O manager when the driver loads.
///
/// # Safety
///
/// Must only be called by the kernel, with a valid `driver` object and
/// `registry_path` that stay valid for the duration of the call.
#[unsafe(export_name = "DriverEntry")]
pub unsafe extern "system" fn driver_entry(
    driver: PDRIVER_OBJECT,
    registry_path: PCUNICODE_STRING,
) -> NTSTATUS {
    const WDF_DRIVER_CONFIG_SIZE: usize = core::mem::size_of::<WDF_DRIVER_CONFIG>();
    const { assert!(WDF_DRIVER_CONFIG_SIZE <= ULONG::MAX as usize) };

    let mut driver_config = WDF_DRIVER_CONFIG {
        #[allow(clippy::cast_possible_truncation)] // checked by the const assert above
        Size: WDF_DRIVER_CONFIG_SIZE as ULONG,
        EvtDriverDeviceAdd: Some(evt_driver_device_add),
        EvtDriverUnload: Some(evt_driver_unload),
        ..WDF_DRIVER_CONFIG::default()
    };

    println!("soundboard-vad: EvtDriverEntry");

    let mut wdf_driver: WDFDRIVER = core::ptr::null_mut();
    // SAFETY: ... (as before), `wdf_driver` is a valid output location.
    let status = unsafe {
        call_unsafe_wdf_function_binding!(
            WdfDriverCreate, driver, registry_path, WDF_NO_OBJECT_ATTRIBUTES,
            &mut driver_config, &mut wdf_driver,
        )
    };
    if !nt_success(status) {
        return status;
    }

    let mut acx_cfg = wdf_init::acx_driver_config();
    let acx_driver_initialize = acx_fn!(AcxDriverInitializeTableIndex as PFN_ACXDRIVERINITIALIZE);
    // SAFETY: `wdf_driver` was just created; `acx_cfg` is initialized.
    let status =  unsafe { acx_driver_initialize(acx_call::globals(), wdf_driver, &mut acx_cfg) };
    println!("soundboard-vad:AcxDriverInitialize {status:#010x}");
    
    status
}
//
// /// Called by the framework when PnP reports a device for this driver.
// extern "C" fn evt_driver_device_add(_driver: WDFDRIVER, mut device_init: PWDFDEVICE_INIT) -> NTSTATUS {
//     println!("soundboard-vad: EvtDriverDeviceAdd");
//
//     let mut device: WDFDEVICE = core::ptr::null_mut();
//     let mut attributes = wdf_context::attributes::<DeviceContext>();
//
//     // SAFETY: `device_init` is the WDFDEVICE_INIT the framework just handed us
//     // and it has not been used or freed yet. `device` is a valid location for
//     // the output handle. WDF_NO_OBJECT_ATTRIBUTES is documented as allowed.
//     let status = unsafe {
//         call_unsafe_wdf_function_binding!(
//             WdfDeviceCreate,
//             &mut device_init,
//             &mut attributes,
//             &mut device,
//         )
//     };
//
//     if !wdk::nt_success(status) {
//         println!("soundboard-vad: WdfDeviceCreate failed {status:#010x}");
//         return status
//     }
//
//     // SAFETY: `device` was just created successfully with
//     // `attributes::<DeviceContext>()`, so it carries a DeviceContext.
//     let ctx: *mut DeviceContext = unsafe { wdf_context::get(device) };
//     println!("soundboard-vad: device {device:p}, context {ctx:p}");
//
//     status
// }

/// Called by the framework just before the driver image is unloaded.
extern "C" fn evt_driver_unload(_driver: WDFDRIVER) {
    println!("soundboard-vad: EvtDriverUnload");
}
