//! The root (FDO) device: ACX-enabled, owns a one-shot passive timer that
//! creates the first endpoints (one of each kind) once the device is up.
//!
//! The timer is scaffolding. In D7, `endpoint::create_endpoint` is called
//! from the CREATE_ENDPOINT IOCTL instead, and this timer goes away.
//!
//! The root also owns the engine's stream device (stream_ioctl.rs): created in
//! DeviceAdd, its queue purged in ReleaseHardware, deleted in the cleanup callback.

use core::ptr::null_mut;

use wdk::{nt_success, println};
use wdk_sys::{
    call_unsafe_wdf_function_binding, NTSTATUS, PWDFDEVICE_INIT, STATUS_SUCCESS, WDFCMRESLIST,
    WDFDEVICE, WDFDRIVER, WDFOBJECT, WDFTIMER, _WDF_EXECUTION_LEVEL,
};

use crate::endpoint::{self, EndpointKind};
use crate::{acx_call, stream_ioctl, wdf_context, wdf_init};

/// Context on the root device.
pub struct RootContext {
    pub timer: WDFTIMER,
    /// `\\.\SoundboardStream`, or null until it could be created.
    pub stream_device: WDFDEVICE,
    /// Retries creating the stream device (PASSIVE_LEVEL, every second) while the name is
    /// still taken: by the previous root's stream device, which outlives that root for as
    /// long as the engine keeps its handle open (it closes it once its attachments end).
    pub stream_retry: WDFTIMER,
    /// For creating the stream device later.
    pub driver: WDFDRIVER,
}
wdf_context!(RootContext);

/// Delay between PrepareHardware and creating the first endpoint.
const CREATE_DELAY_MS: i64 = 1000;

/// EvtDriverDeviceAdd for the root device.
pub extern "C" fn evt_driver_device_add(
    driver: WDFDRIVER,
    mut device_init: PWDFDEVICE_INIT,
) -> NTSTATUS {
    println!("soundboard-vad: EvtDriverDeviceAdd");


    // Make the root an ACX device, so it can own circuit devices.
    let mut acx_init_cfg = wdf_init::acx_device_init_config();

    let acx_device_init_initialize =
        acx_fn!(AcxDeviceInitInitializeTableIndex as PFN_ACXDEVICEINITINITIALIZE);
    println!(
        "soundboard-vad: AcxDeviceInitInitialize = {:p}, cfg.Size = {}",
        acx_device_init_initialize as *const (),
        acx_init_cfg.Size,
    );
    // SAFETY: `device_init` is valid and not yet passed to WdfDeviceCreate;
    // `acx_init_cfg` is initialized.
    let status = unsafe {
        acx_device_init_initialize(acx_call::globals(), device_init, &mut acx_init_cfg)
    };
    if !nt_success(status) {
        println!("soundboard-vad: root AcxDeviceInitInitialize failed {status:#010x}");
        return status;
    }


    // PnP callbacks: PrepareHardware starts the timer, ReleaseHardware stops it.
    let mut pnp = wdf_init::pnp_power_callbacks();
    pnp.EvtDevicePrepareHardware = Some(evt_root_prepare_hardware);
    pnp.EvtDeviceReleaseHardware = Some(evt_root_release_hardware);
    // SAFETY: `device_init` is the framework's, still unused; `pnp` is
    // initialized and outlives the call (WDF copies it).
    unsafe {
        call_unsafe_wdf_function_binding!(
            WdfDeviceInitSetPnpPowerEventCallbacks,
            device_init,
            &mut pnp,
        );
    }

   
    let mut device: WDFDEVICE = null_mut();
    let mut attributes = wdf_context::attributes::<RootContext>();
    // Deletes the stream device: a driver with a control device next to a PnP device can
    // only unload once it's gone.
    attributes.EvtCleanupCallback = Some(evt_root_cleanup);
    // SAFETY: `device_init` is the framework's and has not been consumed;
    // `attributes` is initialized; `device` is a valid output location.
    let status = unsafe {
        call_unsafe_wdf_function_binding!(
            WdfDeviceCreate,
            &mut device_init,
            &mut attributes,
            &mut device,
        )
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

    // One-shot timer, PASSIVE_LEVEL, parented to the root (deleted with it).
    let mut timer_cfg = wdf_init::timer_config(Some(evt_root_timer));
    // Not the C default: with TRUE, a passive-level timer needs a passive-level
    // parent device, and the root isn't one, so WdfTimerCreate would fail.
    // Nothing here needs serializing.
    timer_cfg.AutomaticSerialization = 0;
    let mut timer_attrs = wdf_init::object_attributes();
    timer_attrs.ParentObject = device.cast();
    timer_attrs.ExecutionLevel = _WDF_EXECUTION_LEVEL::WdfExecutionLevelPassive;
    let mut timer: WDFTIMER = null_mut();
    // SAFETY: both structs are initialized; `timer` is a valid output location.
    let status = unsafe {
        call_unsafe_wdf_function_binding!(WdfTimerCreate, &mut timer_cfg, &mut timer_attrs, &mut timer)
    };
    if !nt_success(status) {
        println!("soundboard-vad: WdfTimerCreate failed {status:#010x}");
        return status;
    }

    // SAFETY: `device` was created with attributes::<RootContext>().
    let ctx: *mut RootContext = unsafe { wdf_context::get(device) };
    // SAFETY: `ctx` points at the live, WDF-allocated RootContext; nothing
    // else can touch it yet (PrepareHardware hasn't run).
    unsafe { (*ctx).timer = timer };

    // The engine's data plane, next to the ACX device. If the name is still taken, the
    // retry timer takes over from PrepareHardware.
    let stream_device = stream_ioctl::create(driver).unwrap_or(null_mut());
    let mut retry_cfg = wdf_init::timer_config(Some(evt_stream_retry));
    retry_cfg.AutomaticSerialization = 0; // as for the endpoint timer above
    let mut retry_attrs = wdf_init::object_attributes();
    retry_attrs.ParentObject = device.cast();
    retry_attrs.ExecutionLevel = _WDF_EXECUTION_LEVEL::WdfExecutionLevelPassive;
    let mut stream_retry: WDFTIMER = null_mut();
    // SAFETY: both structs are initialized; `stream_retry` is a valid output location.
    let status = unsafe {
        call_unsafe_wdf_function_binding!(WdfTimerCreate, &mut retry_cfg, &mut retry_attrs, &mut stream_retry)
    };
    if !nt_success(status) {
        println!("soundboard-vad: stream retry WdfTimerCreate failed {status:#010x}");
        stream_retry = null_mut();
    }
    // SAFETY: as above.
    unsafe {
        (*ctx).stream_device = stream_device;
        (*ctx).stream_retry = stream_retry;
        (*ctx).driver = driver;
    }

    println!("soundboard-vad: root device {device:p} ready");
    STATUS_SUCCESS
}

/// Root PrepareHardware: arm the one-shot timer.
extern "C" fn evt_root_prepare_hardware(
    device: WDFDEVICE,
    _raw: WDFCMRESLIST,
    _translated: WDFCMRESLIST,
) -> NTSTATUS {
    // SAFETY: `device` is the root, which always carries a RootContext.
    let ctx: *mut RootContext = unsafe { wdf_context::get(device) };
    // SAFETY: `ctx` is valid for the device's lifetime; the field was set in DeviceAdd.
    let timer = unsafe { (*ctx).timer };

    // SAFETY: `timer` is a live timer created in DeviceAdd.
    unsafe {
        call_unsafe_wdf_function_binding!(
            WdfTimerStart,
            timer,
            wdf_init::rel_timeout_ms(CREATE_DELAY_MS),
        );
    }
    // SAFETY: as above.
    let (stream_device, stream_retry) = unsafe { ((*ctx).stream_device, (*ctx).stream_retry) };
    if !stream_device.is_null() {
        stream_ioctl::resume(stream_device); // after a stop without removal
    } else if !stream_retry.is_null() {
        // SAFETY: `stream_retry` is a live timer created in DeviceAdd.
        let _ = unsafe {
            call_unsafe_wdf_function_binding!(WdfTimerStart, stream_retry, wdf_init::rel_timeout_ms(STREAM_RETRY_MS))
        };
    }
    println!("soundboard-vad: root PrepareHardware, timer armed");
    STATUS_SUCCESS
}

/// Root ReleaseHardware: make sure the timer can't fire after this.
extern "C" fn evt_root_release_hardware(device: WDFDEVICE, _translated: WDFCMRESLIST) -> NTSTATUS {
    // SAFETY: `device` is the root, which always carries a RootContext.
    let ctx: *mut RootContext = unsafe { wdf_context::get(device) };
    // SAFETY: `ctx` is valid for the device's lifetime.
    let timer = unsafe { (*ctx).timer };

    // SAFETY: `timer` is live. Wait = TRUE is allowed at PASSIVE_LEVEL, where
    // ReleaseHardware runs, and waits out a callback that is already running.
    unsafe {
        call_unsafe_wdf_function_binding!(WdfTimerStop, timer, u8::from(true));
    }
    // SAFETY: as above.
    let stream_retry = unsafe { (*ctx).stream_retry };
    if !stream_retry.is_null() {
        // SAFETY: live timer; Wait = TRUE at PASSIVE_LEVEL waits out a running retry.
        let _ = unsafe { call_unsafe_wdf_function_binding!(WdfTimerStop, stream_retry, u8::from(true)) };
    }
    // Late requests must fail from now on: it's how the engine learns to let go.
    // SAFETY: as above.
    let stream_device = unsafe { (*ctx).stream_device };
    if !stream_device.is_null() {
        stream_ioctl::purge(stream_device);
    }
    println!("soundboard-vad: root ReleaseHardware");
    STATUS_SUCCESS
}

/// How often the root retries creating its stream device while the name is taken.
const STREAM_RETRY_MS: i64 = 1000;

/// Retry timer (PASSIVE_LEVEL): create the stream device, or try again in a second.
extern "C" fn evt_stream_retry(timer: WDFTIMER) {
    // SAFETY: `timer` is the live timer WDF is calling us for; its parent is the root.
    let root: WDFDEVICE = unsafe { call_unsafe_wdf_function_binding!(WdfTimerGetParentObject, timer) }.cast();
    // SAFETY: the root carries a RootContext.
    let ctx: *mut RootContext = unsafe { wdf_context::get(root) };
    // SAFETY: valid while the root exists; only this timer and the PnP callbacks (which
    // stop it first) touch these fields after DeviceAdd.
    let (driver, existing) = unsafe { ((*ctx).driver, (*ctx).stream_device) };
    if !existing.is_null() {
        return;
    }
    match stream_ioctl::create(driver) {
        // SAFETY: as above.
        Some(device) => unsafe { (*ctx).stream_device = device },
        None => {
            // SAFETY: re-arming our own live timer.
            let _ = unsafe {
                call_unsafe_wdf_function_binding!(WdfTimerStart, timer, wdf_init::rel_timeout_ms(STREAM_RETRY_MS))
            };
        }
    }
}

/// Root EvtCleanupCallback (PASSIVE_LEVEL, after the framework is done with the root):
/// delete the stream device, or the driver can never unload.
extern "C" fn evt_root_cleanup(object: WDFOBJECT) {
    // SAFETY: registered only on the root, which carries a RootContext.
    let ctx: *mut RootContext = unsafe { wdf_context::get(object) };
    // SAFETY: valid during cleanup; nothing else uses it now.
    let stream_device = unsafe { core::mem::replace(&mut (*ctx).stream_device, null_mut()) };
    if !stream_device.is_null() {
        stream_ioctl::delete(stream_device);
        println!("soundboard-vad: stream device deleted");
    }
}

/// The endpoints the timer creates until D7's CREATE_ENDPOINT IOCTL replaces it:
/// one of each kind. Slots are shared by all kinds.
const SCAFFOLD_ENDPOINTS: [(u32, EndpointKind, &str); 3] = [
    (0, EndpointKind::Speaker, "Soundboard Speaker"),
    (1, EndpointKind::Mic, "Soundboard Mic"),
    (2, EndpointKind::Cable, "Soundboard Cable"),
];

/// Timer callback (PASSIVE_LEVEL): create the scaffold endpoints.
extern "C" fn evt_root_timer(timer: WDFTIMER) {
    // SAFETY: `timer` is the live timer WDF is calling us for.
    let parent = unsafe { call_unsafe_wdf_function_binding!(WdfTimerGetParentObject, timer) };
    let root: WDFDEVICE = parent.cast();

    for (slot, kind, name) in SCAFFOLD_ENDPOINTS {
        let status = endpoint::create_endpoint(root, slot, kind, name);
        if nt_success(status) {
            println!("soundboard-vad: endpoint slot {slot} ({kind:?}) created");
        } else {
            println!("soundboard-vad: create_endpoint(slot {slot}, {kind:?}) failed {status:#010x}");
        }
    }
}
