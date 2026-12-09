//! WDF control devices next to the ACX root device: how both of the driver's user-mode
//! doors are built (driver notes, "Control devices", spike 2). ACX owns the root device's
//! request dispatch, so user mode never talks to that one.
//!
//! - `\\.\SoundboardStream` (stream_ioctl.rs): the engine's data plane.
//! - `\\.\SoundboardControl` (control_ioctl.rs): the controller's endpoint management.
//!
//! Both: SYSTEM and Administrators only, exclusive (one handle at a time), a parallel queue
//! that isn't power-managed, callbacks at PASSIVE_LEVEL. Created in the root's DeviceAdd
//! (retried while the name is taken, see root.rs), queue purged in its ReleaseHardware,
//! deleted in its cleanup callback: without that delete the driver can't unload.

use core::ptr::null_mut;

use wdk::{nt_success, println};
use wdk_sys::{
    call_unsafe_wdf_function_binding, NTSTATUS, PFN_WDF_FILE_CLEANUP, PFN_WDF_IO_IN_CALLER_CONTEXT,
    PFN_WDF_IO_QUEUE_IO_DEVICE_CONTROL, STATUS_INSUFFICIENT_RESOURCES, WDFDEVICE, WDFDRIVER, WDFQUEUE,
    WDF_NO_OBJECT_ATTRIBUTES, _WDF_EXECUTION_LEVEL, _WDF_TRI_STATE,
};

use crate::attach::RequestContext;
use crate::ustr::OwnedUnicode;
use crate::{wdf_context, wdf_init};

/// SYSTEM (the service) and Administrators (dev and test tools) only. Never Everyone: the
/// stream device hands out kernel-locked memory and kernel-signaled events, and the control
/// device creates devices.
const SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)";

/// What makes one control device different from the other.
pub struct Spec {
    /// What logs call it.
    pub what: &'static str,
    pub nt_name: &'static str,
    pub link: &'static str,
    /// The device-control handler (PASSIVE_LEVEL).
    pub device_control: PFN_WDF_IO_QUEUE_IO_DEVICE_CONTROL,
    /// Runs in the caller's thread first (it must enqueue or complete each request).
    pub in_caller_context: PFN_WDF_IO_IN_CALLER_CONTEXT,
    /// The handle closing.
    pub file_cleanup: PFN_WDF_FILE_CLEANUP,
    /// Give every request a `RequestContext` (held requests need one).
    pub request_context: bool,
}

/// Create the device, or log why not. A name collision repeats every second while a previous
/// root's device lingers (its user still has it open): said once per device.
pub fn create(driver: WDFDRIVER, spec: &Spec, said_collision: &core::sync::atomic::AtomicBool) -> Option<WDFDEVICE> {
    match create_inner(driver, spec) {
        Ok(device) => {
            said_collision.store(false, core::sync::atomic::Ordering::Relaxed);
            println!("soundboard-vad: {} device {} ready", spec.what, spec.link);
            Some(device)
        }
        Err(status) => {
            let collision = status == wdk_sys::STATUS_OBJECT_NAME_COLLISION;
            if !collision || !said_collision.swap(true, core::sync::atomic::Ordering::Relaxed) {
                println!("soundboard-vad: {} device not created: {status:#010x} (retrying)", spec.what);
            }
            None
        }
    }
}

fn create_inner(driver: WDFDRIVER, spec: &Spec) -> Result<WDFDEVICE, NTSTATUS> {
    let (Some(sddl), Some(name), Some(link)) = (
        OwnedUnicode::new(SDDL),
        OwnedUnicode::new(spec.nt_name),
        OwnedUnicode::new(spec.link),
    ) else {
        return Err(STATUS_INSUFFICIENT_RESOURCES);
    };
    let sddl = sddl.as_unicode();
    let name = name.as_unicode();
    let link = link.as_unicode();

    // SAFETY: `driver` is our live driver object; `sddl` outlives the call.
    let init = unsafe { call_unsafe_wdf_function_binding!(WdfControlDeviceInitAllocate, driver, &sddl) };
    if init.is_null() {
        return Err(STATUS_INSUFFICIENT_RESOURCES);
    }
    // Until WdfDeviceCreate succeeds we own `init`, and free it on any failure.
    let free_init = |status: NTSTATUS| {
        // SAFETY: `init` came from WdfControlDeviceInitAllocate and wasn't consumed.
        unsafe { call_unsafe_wdf_function_binding!(WdfDeviceInitFree, init) };
        status
    };

    // SAFETY: `init` is live; `name` outlives the call.
    let status = unsafe { call_unsafe_wdf_function_binding!(WdfDeviceInitAssignName, init, &name) };
    if !nt_success(status) {
        return Err(free_init(status));
    }
    // SAFETY: `init` is live. One open handle at a time: one engine host, one controller.
    unsafe { call_unsafe_wdf_function_binding!(WdfDeviceInitSetExclusive, init, 1) };
    if spec.in_caller_context.is_some() {
        // SAFETY: as above; the callback is a 'static fn.
        unsafe {
            call_unsafe_wdf_function_binding!(WdfDeviceInitSetIoInCallerContextCallback, init, spec.in_caller_context);
        }
    }
    if spec.file_cleanup.is_some() {
        let mut file_cfg = wdf_init::fileobject_config(None, None, spec.file_cleanup);
        // SAFETY: `init` is live; `file_cfg` is initialized (WDF copies it).
        unsafe {
            call_unsafe_wdf_function_binding!(WdfDeviceInitSetFileObjectConfig, init, &mut file_cfg, WDF_NO_OBJECT_ATTRIBUTES);
        }
    }
    if spec.request_context {
        let mut request_attrs = wdf_context::attributes::<RequestContext>();
        // SAFETY: as above.
        unsafe { call_unsafe_wdf_function_binding!(WdfDeviceInitSetRequestAttributes, init, &mut request_attrs) };
    }

    let mut attrs = wdf_init::object_attributes();
    // Its callbacks (queue, file cleanup) run at PASSIVE_LEVEL.
    attrs.ExecutionLevel = _WDF_EXECUTION_LEVEL::WdfExecutionLevelPassive;
    let mut init_in_out = init;
    let mut device: WDFDEVICE = null_mut();
    // SAFETY: `init_in_out` is our unconsumed init; `attrs` is initialized; `device` is a
    // valid out-slot.
    let status = unsafe {
        call_unsafe_wdf_function_binding!(WdfDeviceCreate, &mut init_in_out, &mut attrs, &mut device)
    };
    if !nt_success(status) {
        // A control device's init isn't freed by a failed WdfDeviceCreate.
        return Err(free_init(status));
    }

    // From here on we own `device`: delete it on failure.
    let fail = |status: NTSTATUS| {
        delete(device);
        status
    };
    // SAFETY: `device` is live; `link` outlives the call.
    let status = unsafe { call_unsafe_wdf_function_binding!(WdfDeviceCreateSymbolicLink, device, &link) };
    if !nt_success(status) {
        return Err(fail(status));
    }

    let mut queue_cfg = wdf_init::io_queue_config_default_parallel();
    queue_cfg.PowerManaged = _WDF_TRI_STATE::WdfFalse; // a control device has no power states
    queue_cfg.EvtIoDeviceControl = spec.device_control;
    let mut queue: WDFQUEUE = null_mut();
    // SAFETY: `device` is live; `queue_cfg` is initialized; `queue` is a valid out-slot.
    let status = unsafe {
        call_unsafe_wdf_function_binding!(WdfIoQueueCreate, device, &mut queue_cfg, WDF_NO_OBJECT_ATTRIBUTES, &mut queue)
    };
    if !nt_success(status) {
        return Err(fail(status));
    }

    // SAFETY: `device` is a fully set-up control device.
    unsafe { call_unsafe_wdf_function_binding!(WdfControlFinishInitializing, device) };
    Ok(device)
}

/// Delete a control device (the root's cleanup callback, at PASSIVE_LEVEL). If its user
/// still has it open, it lingers until the handle closes, and so does the driver.
pub fn delete(device: WDFDEVICE) {
    // SAFETY: `device` is one of our control devices, deleted once.
    unsafe { call_unsafe_wdf_function_binding!(WdfObjectDelete, device.cast()) };
}

/// Fail queued and future queued requests (the root is going away): how users learn to
/// let go.
pub fn purge(device: WDFDEVICE) {
    // SAFETY: `device` is our live control device.
    let queue = unsafe { call_unsafe_wdf_function_binding!(WdfDeviceGetDefaultQueue, device) };
    if !queue.is_null() {
        // SAFETY: `queue` is its live default queue; we're at PASSIVE_LEVEL.
        unsafe { call_unsafe_wdf_function_binding!(WdfIoQueuePurgeSynchronously, queue) };
    }
}

/// Accept requests again (the root restarted without being removed).
pub fn resume(device: WDFDEVICE) {
    // SAFETY: `device` is our live control device.
    let queue = unsafe { call_unsafe_wdf_function_binding!(WdfDeviceGetDefaultQueue, device) };
    if !queue.is_null() {
        // SAFETY: `queue` is its live default queue.
        unsafe { call_unsafe_wdf_function_binding!(WdfIoQueueStart, queue) };
    }
}
