//! The root (FDO) device: ACX-enabled, the parent of every endpoint child, and the owner of
//! the driver's two control devices (ctl_device.rs):
//! - `\\.\SoundboardControl` (control_ioctl.rs): the controller creates and destroys
//!   endpoints through it. Nothing exists at boot (D7).
//! - `\\.\SoundboardStream` (stream_ioctl.rs): the engine attaches its rings through it.
//!
//! Both are created in DeviceAdd, their queues purged in ReleaseHardware, and deleted in the
//! cleanup callback. While a name is still taken (a previous root's device lingers because
//! its user still has it open), a passive timer retries every second.

use core::ptr::null_mut;
use core::sync::atomic::AtomicBool;

use wdk::{nt_success, println};
use wdk_sys::{
    call_unsafe_wdf_function_binding, NTSTATUS, PWDFDEVICE_INIT, STATUS_SUCCESS, WDFCMRESLIST, WDFDEVICE,
    WDFDRIVER, WDFOBJECT, WDFTIMER, _WDF_EXECUTION_LEVEL,
};

use crate::pool::POOL;
use crate::{acx_call, control_ioctl, ctl_device, stream_ioctl, wdf_context, wdf_init};

/// The two control devices, in the order they're created.
const DEVICES: [(&ctl_device::Spec, &AtomicBool); 2] = [
    (&control_ioctl::SPEC, &control_ioctl::SAID_COLLISION),
    (&stream_ioctl::SPEC, &stream_ioctl::SAID_COLLISION),
];

/// Context on the root device.
pub struct RootContext {
    /// `DEVICES`' devices, or null until they could be created.
    pub ctl_devices: [WDFDEVICE; 2],
    /// Retries creating a missing control device (PASSIVE_LEVEL, every second).
    pub retry: WDFTIMER,
    /// For creating them later.
    pub driver: WDFDRIVER,
}
wdf_context!(RootContext);

/// How often the root retries creating a control device while its name is taken.
const RETRY_MS: i64 = 1000;

/// EvtDriverDeviceAdd for the root device.
pub extern "C" fn evt_driver_device_add(driver: WDFDRIVER, mut device_init: PWDFDEVICE_INIT) -> NTSTATUS {
    println!("soundboard-vad: EvtDriverDeviceAdd");

    // Make the root an ACX device, so it can own circuit devices.
    let mut acx_init_cfg = wdf_init::acx_device_init_config();
    let acx_device_init_initialize = acx_fn!(AcxDeviceInitInitializeTableIndex as PFN_ACXDEVICEINITINITIALIZE);
    // SAFETY: `device_init` is valid and not yet passed to WdfDeviceCreate;
    // `acx_init_cfg` is initialized.
    let status = unsafe { acx_device_init_initialize(acx_call::globals(), device_init, &mut acx_init_cfg) };
    if !nt_success(status) {
        println!("soundboard-vad: root AcxDeviceInitInitialize failed {status:#010x}");
        return status;
    }

    let mut pnp = wdf_init::pnp_power_callbacks();
    pnp.EvtDevicePrepareHardware = Some(evt_root_prepare_hardware);
    pnp.EvtDeviceReleaseHardware = Some(evt_root_release_hardware);
    // SAFETY: `device_init` is the framework's, still unused; `pnp` is
    // initialized and outlives the call (WDF copies it).
    unsafe { call_unsafe_wdf_function_binding!(WdfDeviceInitSetPnpPowerEventCallbacks, device_init, &mut pnp) };

    let mut device: WDFDEVICE = null_mut();
    let mut attributes = wdf_context::attributes::<RootContext>();
    // Deletes the control devices: a driver with control devices next to a PnP device can
    // only unload once they're gone.
    attributes.EvtCleanupCallback = Some(evt_root_cleanup);
    // SAFETY: `device_init` is the framework's and has not been consumed;
    // `attributes` is initialized; `device` is a valid output location.
    let status = unsafe {
        call_unsafe_wdf_function_binding!(WdfDeviceCreate, &mut device_init, &mut attributes, &mut device)
    };
    if !nt_success(status) {
        println!("soundboard-vad: root WdfDeviceCreate failed {status:#010x}");
        return status;
    }

    let mut acx_cfg = wdf_init::acx_device_config();
    let acx_device_initialize = acx_fn!(AcxDeviceInitializeTableIndex as PFN_ACXDEVICEINITIALIZE);
    // SAFETY: `device` was just created from an ACX-initialized device_init.
    let status = unsafe { acx_device_initialize(acx_call::globals(), device, &mut acx_cfg) };
    if !nt_success(status) {
        println!("soundboard-vad: root AcxDeviceInitialize failed {status:#010x}");
        return status;
    }

    // The retry timer: one-shot, PASSIVE_LEVEL, parented to the root (deleted with it).
    let mut retry_cfg = wdf_init::timer_config(Some(evt_retry));
    // Not the C default: with TRUE, a passive-level timer needs a passive-level parent
    // device, and the root isn't one, so WdfTimerCreate would fail. Nothing to serialize.
    retry_cfg.AutomaticSerialization = 0;
    let mut retry_attrs = wdf_init::object_attributes();
    retry_attrs.ParentObject = device.cast();
    retry_attrs.ExecutionLevel = _WDF_EXECUTION_LEVEL::WdfExecutionLevelPassive;
    let mut retry: WDFTIMER = null_mut();
    // SAFETY: both structs are initialized; `retry` is a valid output location.
    let status = unsafe { call_unsafe_wdf_function_binding!(WdfTimerCreate, &mut retry_cfg, &mut retry_attrs, &mut retry) };
    if !nt_success(status) {
        println!("soundboard-vad: retry WdfTimerCreate failed {status:#010x}");
        retry = null_mut();
    }

    // SAFETY: `device` was created with attributes::<RootContext>().
    let ctx: *mut RootContext = unsafe { wdf_context::get(device) };
    // The control devices; a missing one is retried from PrepareHardware.
    let ctl_devices = DEVICES.map(|(spec, said)| ctl_device::create(driver, spec, said).unwrap_or(null_mut()));
    // SAFETY: `ctx` points at the live, WDF-allocated RootContext; nothing else can touch it
    // yet (PrepareHardware hasn't run).
    unsafe {
        (*ctx).ctl_devices = ctl_devices;
        (*ctx).retry = retry;
        (*ctx).driver = driver;
    }

    // Children are created under this root from now on (CREATE_ENDPOINT).
    POOL.set_root(device);
    println!("soundboard-vad: root device {device:p} ready");
    STATUS_SUCCESS
}

/// Root PrepareHardware: accept requests (again), or retry creating a missing control device.
extern "C" fn evt_root_prepare_hardware(device: WDFDEVICE, _raw: WDFCMRESLIST, _translated: WDFCMRESLIST) -> NTSTATUS {
    // SAFETY: `device` is the root, which always carries a RootContext.
    let ctx: *mut RootContext = unsafe { wdf_context::get(device) };
    // SAFETY: `ctx` is valid for the device's lifetime; set in DeviceAdd.
    let (devices, retry) = unsafe { ((*ctx).ctl_devices, (*ctx).retry) };
    for d in devices.iter().filter(|d| !d.is_null()) {
        ctl_device::resume(*d); // after a stop without removal
    }
    if devices.iter().any(|d| d.is_null()) && !retry.is_null() {
        // SAFETY: `retry` is a live timer created in DeviceAdd.
        let _ = unsafe { call_unsafe_wdf_function_binding!(WdfTimerStart, retry, wdf_init::rel_timeout_ms(RETRY_MS)) };
    }
    println!("soundboard-vad: root PrepareHardware");
    STATUS_SUCCESS
}

/// Root ReleaseHardware: no more retries, and late requests fail from now on: it's how the
/// controller and the engine learn to let go.
extern "C" fn evt_root_release_hardware(device: WDFDEVICE, _translated: WDFCMRESLIST) -> NTSTATUS {
    // SAFETY: `device` is the root, which always carries a RootContext.
    let ctx: *mut RootContext = unsafe { wdf_context::get(device) };
    // SAFETY: `ctx` is valid for the device's lifetime.
    let (devices, retry) = unsafe { ((*ctx).ctl_devices, (*ctx).retry) };
    if !retry.is_null() {
        // SAFETY: live timer; Wait = TRUE at PASSIVE_LEVEL waits out a running retry.
        let _ = unsafe { call_unsafe_wdf_function_binding!(WdfTimerStop, retry, u8::from(true)) };
    }
    for d in devices.iter().filter(|d| !d.is_null()) {
        ctl_device::purge(*d);
    }
    println!("soundboard-vad: root ReleaseHardware");
    STATUS_SUCCESS
}

/// Retry timer (PASSIVE_LEVEL): create the missing control devices, or try again in a second.
extern "C" fn evt_retry(timer: WDFTIMER) {
    // SAFETY: `timer` is the live timer WDF is calling us for; its parent is the root.
    let root: WDFDEVICE = unsafe { call_unsafe_wdf_function_binding!(WdfTimerGetParentObject, timer) }.cast();
    // SAFETY: the root carries a RootContext.
    let ctx: *mut RootContext = unsafe { wdf_context::get(root) };
    // SAFETY: valid while the root exists; only this timer and the PnP callbacks (which
    // stop it first) touch these fields after DeviceAdd.
    let driver = unsafe { (*ctx).driver };
    let mut missing = false;
    for (i, (spec, said)) in DEVICES.iter().enumerate() {
        // SAFETY: as above.
        if !unsafe { (*ctx).ctl_devices[i] }.is_null() {
            continue;
        }
        match ctl_device::create(driver, spec, said) {
            // SAFETY: as above.
            Some(device) => unsafe { (*ctx).ctl_devices[i] = device },
            None => missing = true,
        }
    }
    if missing {
        // SAFETY: re-arming our own live timer.
        let _ = unsafe { call_unsafe_wdf_function_binding!(WdfTimerStart, timer, wdf_init::rel_timeout_ms(RETRY_MS)) };
    }
}

/// Root EvtCleanupCallback (PASSIVE_LEVEL, after the framework is done with the root):
/// forget the root, and delete the control devices, or the driver can never unload.
extern "C" fn evt_root_cleanup(object: WDFOBJECT) {
    POOL.set_root(null_mut());
    // SAFETY: registered only on the root, which carries a RootContext.
    let ctx: *mut RootContext = unsafe { wdf_context::get(object) };
    // SAFETY: valid during cleanup; nothing else uses it now.
    let devices = unsafe { core::mem::replace(&mut (*ctx).ctl_devices, [null_mut(); 2]) };
    for (d, (spec, _)) in devices.iter().zip(DEVICES.iter()).filter(|(d, _)| !d.is_null()) {
        ctl_device::delete(*d);
        println!("soundboard-vad: {} device deleted", spec.what);
    }
}
