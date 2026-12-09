//! Endpoint (child PDO) creation. Port of the spike's Spike_CreateChild
//! (Device.cpp:671-746), steps a-k.
//!
//! Ownership rules, which this file keeps as two explicit error paths:
//! - Until WdfDeviceCreate succeeds, we own the PWDFDEVICE_INIT from
//!   WdfPdoInitAllocate: any failure (including WdfDeviceCreate's) must call
//!   WdfDeviceInitFree.
//! - Once WdfDeviceCreate succeeds, WDF owns the init and we own the child
//!   device: any failure must call WdfObjectDelete(child).

use alloc::format;
use core::{
    cell::UnsafeCell,
    mem::size_of,
    ptr::null_mut,
    sync::atomic::AtomicU32,
};

use wdk::{nt_success, println};
use wdk_sys::{
    call_unsafe_wdf_function_binding,
    ntddk::{
        ExAllocatePool2, ExFreePoolWithTag, IoGetDevicePropertyData, IoSetDevicePropertyData,
        KeAcquireSpinLockRaiseToDpc, KeReleaseSpinLock,
    },
    DEVPROPKEY, GUID, KSPIN_LOCK, NTSTATUS, POOL_FLAG_NON_PAGED, PWDFDEVICE_INIT,
    STATUS_INSUFFICIENT_RESOURCES, STATUS_INVALID_PARAMETER, STATUS_SUCCESS, WDFCMRESLIST, WDFDEVICE,
    WDFOBJECT,
};

use crate::{
    acx::{ACXCIRCUIT, _ACX_DEVICEINIT_CONFIG_FLAGS},
    acx_call,
    attach::{self, AttachSlot},
    circuit::{self, Flow},
    loopback::Ring,
    pool::POOL,
    ustr::OwnedUnicode,
    wdf_context, wdf_init,
};

/// Longest endpoint name, in UTF-16 units, without the NUL.
pub const NAME_MAX: usize = 63;

/// What a child device is (see the notes' design decisions): one Windows device each.
/// `#[repr(u32)]` with Speaker = 0, so a zero-filled context holds a valid value.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum EndpointKind {
    /// One render circuit.
    Speaker = 0,
    /// One capture circuit.
    Mic = 1,
    /// Render + capture circuits on the one child, with the loopback ring between them.
    Cable = 2,
}

impl EndpointKind {
    /// Device ID and hardware ID. Each has its own model in sb_driver.inx.
    const fn device_id(self) -> &'static str {
        match self {
            EndpointKind::Speaker => r"Soundboard\Speaker",
            EndpointKind::Mic => r"Soundboard\Mic",
            EndpointKind::Cable => r"Soundboard\Cable",
        }
    }

    /// From the control ABI's `KIND_*`.
    pub const fn from_control(kind: u32) -> Option<Self> {
        match kind {
            sb_ring::control::KIND_SPEAKER => Some(EndpointKind::Speaker),
            sb_ring::control::KIND_MIC => Some(EndpointKind::Mic),
            sb_ring::control::KIND_CABLE => Some(EndpointKind::Cable),
            _ => None,
        }
    }

    pub const fn has(self, flow: Flow) -> bool {
        matches!(
            (self, flow),
            (EndpointKind::Speaker | EndpointKind::Cable, Flow::Render)
                | (EndpointKind::Mic | EndpointKind::Cable, Flow::Capture)
        )
    }
}

/// Context on each endpoint (child) device.
///
/// The name is a fixed buffer, not a String: WDF zero-fills the context and
/// frees it without running Drop (see wdf_context.rs).
pub struct EndpointContext {
    /// Added in PrepareHardware, removed (and nulled) in ReleaseHardware.
    pub render: ACXCIRCUIT,
    pub capture: ACXCIRCUIT,
    pub slot: u32,
    pub kind: EndpointKind,
    /// Cables only (null otherwise). Allocated with the child, freed in its
    /// EvtDestroyCallback, after its circuits and their streams are gone.
    pub loopback: *mut LoopbackRing,
    /// The engine's attachments, by `attach::slot_index`: render half, capture half.
    pub attach: [AttachSlot; 2],
    /// `sb_ring::control::FALLBACK_*`: what the timer pass does with no engine attached.
    /// Loopback only for cables (checked by the control device). Changeable while running.
    pub fallback: AtomicU32,
    /// UTF-16, NUL-terminated (the buffer is one longer than NAME_MAX).
    pub name: [u16; NAME_MAX + 1],
}
wdf_context!(EndpointContext);

/// A cable's loopback ring behind a spin lock: the render timer writes and the
/// capture timer reads, both at DISPATCH_LEVEL, maybe on different CPUs.
/// All zero is valid (an empty ring and an initialized spin lock), which is what
/// ExAllocatePool2 hands back.
pub struct LoopbackRing {
    lock: UnsafeCell<KSPIN_LOCK>,
    ring: UnsafeCell<Ring>,
}

impl LoopbackRing {
    /// Runs `f` with the ring, holding the lock (at DISPATCH_LEVEL meanwhile).
    /// Keep `f` short (one packet's copy) and don't take other locks in it.
    pub fn with<R>(&self, f: impl FnOnce(&mut Ring) -> R) -> R {
        // SAFETY: `lock` is a valid spin lock living as long as `self`; UnsafeCell
        // makes the kernel writing to it through `&self` sound.
        let irql = unsafe { KeAcquireSpinLockRaiseToDpc(self.lock.get()) };
        // SAFETY: we hold `lock`, and all access to `ring` goes through here.
        let r = f(unsafe { &mut *self.ring.get() });
        // SAFETY: acquired above, at `irql`.
        unsafe { KeReleaseSpinLock(self.lock.get(), irql) };
        r
    }
}

/// Pool tag for the loopback ring: "SbLb" in !poolused.
const LOOPBACK_TAG: u32 = u32::from_le_bytes(*b"SbLb");

/// DEVPKEY_Device_FriendlyName {a45c254e-df1c-4efd-8020-67d146a850e0}, 14.
const DEVPKEY_DEVICE_FRIENDLY_NAME: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID {
        Data1: 0xa45c_254e,
        Data2: 0xdf1c,
        Data3: 0x4efd,
        Data4: [0x80, 0x20, 0x67, 0xd1, 0x46, 0xa8, 0x50, 0xe0],
    },
    pid: 14,
};
const DEVPROP_TYPE_STRING: u32 = 0x12;
const LOCALE_NEUTRAL: u32 = 0;
const PLUGPLAY_PROPERTY_PERSISTENT: u32 = 0x1;

/// GUID_DEVCLASS_MEDIA {4d36e96c-e325-11ce-bfc1-08002be10318}.
const GUID_DEVCLASS_MEDIA: GUID = GUID {
    Data1: 0x4d36_e96c,
    Data2: 0xe325,
    Data3: 0x11ce,
    Data4: [0xbf, 0xc1, 0x08, 0x00, 0x2b, 0xe1, 0x03, 0x18],
};

/// SDDL_DEVOBJ_SYS_ALL_ADM_RWX_WORLD_RWX_RES_RWX, what the ACX samples use.
/// Replace with the exact string from the spike if it differs.
const MEDIA_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GRGWGX;;;BA)(A;;GRGWGX;;;WD)(A;;GRGWGX;;;RC)";

/// Location text shown in Device Manager.
const CHILD_LOCATION: &str = "Soundboard virtual audio";

/// en-US.
const LOCALE_EN_US: u32 = 0x409;


/// Create one endpoint device of `kind` under `root`, in `slot` (reserved in the pool by the
/// caller), shown as `name`, with `fallback`. Slots are shared by all kinds, so instance IDs
/// stay unique among the root's children. Must run at PASSIVE_LEVEL.
pub fn create_endpoint(root: WDFDEVICE, slot: u32, kind: EndpointKind, name: &str, fallback: u32) -> NTSTATUS {
    // Checked up front so nothing has to be undone for a bad name.
    if name.is_empty() || name.encode_utf16().count() > NAME_MAX {
        return STATUS_INVALID_PARAMETER;
    }

    // a. Allocate the PDO init.
    // SAFETY: `root` is a live FDO; we're at PASSIVE_LEVEL.
    let init = unsafe { call_unsafe_wdf_function_binding!(WdfPdoInitAllocate, root) };
    if init.is_null() {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    // b-h. Error path 1: we still own `init`.
    let status = configure_child_init(init, slot, kind, name);
    if !nt_success(status) {
        println!("soundboard-vad: child init setup failed {status:#010x}");
        free_init(init);
        return status;
    }

    // i. Create the child device.
    let mut attributes = wdf_context::attributes::<EndpointContext>();
    // Cleanup: leaves the endpoint table and ends the engine's attachments as the child
    // goes away. Destroy: frees the loopback ring once everything under the child is gone.
    attributes.EvtCleanupCallback = Some(evt_child_cleanup);
    attributes.EvtDestroyCallback = Some(evt_child_destroy);
    let mut init_in_out = init; // WdfDeviceCreate nulls this on success.
    let mut child: WDFDEVICE = null_mut();
    // SAFETY: `init_in_out` is our unconsumed PDO init; `attributes` is
    // initialized; `child` is a valid output location.
    let status = unsafe {
        call_unsafe_wdf_function_binding!(WdfDeviceCreate, &mut init_in_out, &mut attributes, &mut child)
    };
    if !nt_success(status) {
        println!("soundboard-vad: child WdfDeviceCreate failed {status:#010x}");
        // Still error path 1: on failure the init was not consumed.
        free_init(init);
        return status;
    }

    // j-k. Error path 2: WDF owns the init, we own `child`.
    let status = attach_child(root, child, slot, kind, name, fallback);
    if !nt_success(status) {
        println!("soundboard-vad: attaching child failed {status:#010x}");
        delete_device(child);
        return status;
    }

    STATUS_SUCCESS
}

/// Steps b-h. Any failure here is cleaned up by the caller with WdfDeviceInitFree.
fn configure_child_init(init: PWDFDEVICE_INIT, slot: u32, kind: EndpointKind, name: &str) -> NTSTATUS {
    let (Some(sddl), Some(device_id), Some(instance_id), Some(description), Some(location)) = (
        OwnedUnicode::new(MEDIA_SDDL),
        OwnedUnicode::new(kind.device_id()),
        OwnedUnicode::new(&format!("{slot}")),
        OwnedUnicode::new(name),
        OwnedUnicode::new(CHILD_LOCATION),
    ) else {
        return STATUS_INVALID_PARAMETER;
    };
    let sddl = sddl.as_unicode();
    let device_id_u = device_id.as_unicode();
    let instance_id = instance_id.as_unicode();
    let description = description.as_unicode();
    let location = location.as_unicode();

    // b. Raw PDO in the MEDIA class.
    // SAFETY: `init` is our live PDO init; the GUID outlives the call.
    check!(unsafe {
        call_unsafe_wdf_function_binding!(WdfPdoInitAssignRawDevice, init, &GUID_DEVCLASS_MEDIA)
    });

    // c. SDDL.
    // SAFETY: `init` is live; `sddl` points into a buffer alive for this fn.
    check!(unsafe { call_unsafe_wdf_function_binding!(WdfDeviceInitAssignSDDLString, init, &sddl) });

    // d. Device ID + hardware ID.
    // SAFETY: as above.
    check!(unsafe { call_unsafe_wdf_function_binding!(WdfPdoInitAssignDeviceID, init, &device_id_u) });
    // SAFETY: as above.
    check!(unsafe { call_unsafe_wdf_function_binding!(WdfPdoInitAddHardwareID, init, &device_id_u) });

    // e. Instance ID = slot number.
    // SAFETY: as above.
    check!(unsafe { call_unsafe_wdf_function_binding!(WdfPdoInitAssignInstanceID, init, &instance_id) });

    // f. Device text + default locale.
    // SAFETY: as above.
    check!(unsafe {
        call_unsafe_wdf_function_binding!(
            WdfPdoInitAddDeviceText,
            init,
            &description,
            &location,
            LOCALE_EN_US,
        )
    });
    // SAFETY: `init` is live.
    unsafe { call_unsafe_wdf_function_binding!(WdfPdoInitSetDefaultLocale, init, LOCALE_EN_US) };

    // g. ACX device init, as a raw device.
    let mut acx_init_cfg = wdf_init::acx_device_init_config();
    // The flag is a small positive enum value, so the cast is lossless.
    #[allow(clippy::cast_sign_loss)]
    {
        acx_init_cfg.Flags |= _ACX_DEVICEINIT_CONFIG_FLAGS::AcxDeviceInitConfigRawDevice as u32;
    }
    let acx_device_init_initialize =
        acx_fn!(AcxDeviceInitInitializeTableIndex as PFN_ACXDEVICEINITINITIALIZE);
    // SAFETY: `init` is live and not yet passed to WdfDeviceCreate.
    check!(unsafe { acx_device_init_initialize(acx_call::globals(), init, &mut acx_init_cfg) });

    // h. PnP callbacks on the child.
    let mut pnp = wdf_init::pnp_power_callbacks();
    pnp.EvtDevicePrepareHardware = Some(evt_child_prepare_hardware);
    pnp.EvtDeviceReleaseHardware = Some(evt_child_release_hardware);
    // SAFETY: `init` is live; `pnp` is initialized (WDF copies it).
    unsafe { call_unsafe_wdf_function_binding!(WdfDeviceInitSetPnpPowerEventCallbacks, init, &mut pnp) };

    STATUS_SUCCESS
}

/// Steps j-k. Any failure here is cleaned up by the caller with WdfObjectDelete.
fn attach_child(
    root: WDFDEVICE,
    child: WDFDEVICE,
    slot: u32,
    kind: EndpointKind,
    name: &str,
    fallback: u32,
) -> NTSTATUS {
    // Fill the context before anything can start the child.
    let mut name_buf = [0u16; NAME_MAX + 1];
    // Length checked in create_endpoint; the last element stays 0 (the NUL).
    for (dst, src) in name_buf.iter_mut().zip(name.encode_utf16()) {
        *dst = src;
    }
    // A cable's ring: zero-filled pool memory is an empty ring and a ready lock.
    let loopback: *mut LoopbackRing = if kind == EndpointKind::Cable {
        // SAFETY: plain non-paged allocation at PASSIVE_LEVEL.
        let p = unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, size_of::<LoopbackRing>() as u64, LOOPBACK_TAG) };
        if p.is_null() {
            return STATUS_INSUFFICIENT_RESOURCES;
        }
        p.cast()
    } else {
        null_mut()
    };

    // SAFETY: `child` was created with attributes::<EndpointContext>().
    let ctx: *mut EndpointContext = unsafe { wdf_context::get(child) };
    // SAFETY: `ctx` is the live, zero-filled context; nothing else uses it
    // yet (PrepareHardware can't run before AcxDeviceAddCircuitDevice). From
    // here on, a failure deletes the child, and its destroy callback frees `loopback`.
    unsafe {
        ctx.write(EndpointContext {
            render: null_mut(),
            capture: null_mut(),
            slot,
            kind,
            loopback,
            attach: [AttachSlot::new(), AttachSlot::new()],
            fallback: AtomicU32::new(fallback),
            name: name_buf,
        });
    }

    // The slot (reserved by CREATE_ENDPOINT) gets its child: from now on the engine can find
    // it. Freed in the cleanup callback, which also runs if anything below fails (error
    // path 2 deletes the child).
    check!("register endpoint", POOL.set_child(slot, child));

    // j.
    let mut acx_cfg = wdf_init::acx_device_config();
    let acx_device_initialize = acx_fn!(AcxDeviceInitializeTableIndex as PFN_ACXDEVICEINITIALIZE);
    // SAFETY: `child` was created from an ACX-initialized init.
    check!(unsafe { acx_device_initialize(acx_call::globals(), child, &mut acx_cfg) });

    // k.
    let add_circuit_device =
        acx_fn!(AcxDeviceAddCircuitDeviceTableIndex as PFN_ACXDEVICEADDCIRCUITDEVICE);
    // SAFETY: `root` and `child` are live ACX-initialized devices; at PASSIVE_LEVEL.
    check!(unsafe { add_circuit_device(acx_call::globals(), root, child) });

    STATUS_SUCCESS
}

/// Error path 1.
fn free_init(init: PWDFDEVICE_INIT) {
    // SAFETY: `init` came from WdfPdoInitAllocate and was not consumed by a
    // successful WdfDeviceCreate.
    unsafe { call_unsafe_wdf_function_binding!(WdfDeviceInitFree, init) };
}

/// Error path 2.
fn delete_device(child: WDFDEVICE) {
    // SAFETY: `child` is a device we created and haven't handed to anyone.
    unsafe { call_unsafe_wdf_function_binding!(WdfObjectDelete, child.cast()) };
}

/// Child PrepareHardware: runs on every start, including restarts after a
/// ReleaseHardware, so it sets the name and builds fresh circuits each time:
/// render then capture, whichever the kind has. A cable gets both on one child.
extern "C" fn evt_child_prepare_hardware(
    device: WDFDEVICE,
    _raw: WDFCMRESLIST,
    _translated: WDFCMRESLIST,
) -> NTSTATUS {
    // SAFETY: every child is created with attributes::<EndpointContext>().
    let ctx: *mut EndpointContext = unsafe { wdf_context::get(device) };
    // SAFETY: `ctx` is valid for the device's lifetime; PnP callbacks for one
    // device are serialized, so nothing else is writing it.
    let (slot, kind) = unsafe { ((*ctx).slot, (*ctx).kind) };
    println!("soundboard-vad: child {device:p} (slot {slot}, {kind:?}) PrepareHardware");

    // 1. Friendly name.
    check!(set_friendly_name(device, ctx));

    // 2-3. Circuits. Their names must match the INF's AddInterface reference strings.
    for flow in [Flow::Render, Flow::Capture] {
        if !kind.has(flow) {
            continue;
        }
        match circuit::create_circuit(device, flow) {
            Ok(circuit) => {
                // SAFETY: as above.
                unsafe { *circuit_slot(ctx, flow) = circuit };
                println!("soundboard-vad: circuit {} added ({circuit:p})", flow.circuit_name());
            }
            Err(status) => {
                println!("soundboard-vad: create_circuit({flow:?}) failed {status:#010x}");
                // Don't leave a half-built cable: take out what was added.
                remove_circuits(device, ctx);
                return status;
            }
        }
    }

    // 4. READY in the pool, with the instance path the controller matches Windows' new
    // audio endpoint to.
    let instance = instance_path(device);
    POOL.mark_ready(slot, device, &instance);
    STATUS_SUCCESS
}

/// DEVPKEY_Device_InstanceId {78c34fc8-104a-4aca-9ea4-524d52996e57}, 256.
const DEVPKEY_DEVICE_INSTANCE_ID: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID {
        Data1: 0x78c3_4fc8,
        Data2: 0x104a,
        Data3: 0x4aca,
        Data4: [0x9e, 0xa4, 0x52, 0x4d, 0x52, 0x99, 0x6e, 0x57],
    },
    pid: 256,
};

/// The child's device instance path (e.g. `SOUNDBOARD\SPEAKER\1&1272F71A&0&0`),
/// NUL-terminated; empty if Windows won't say. At PASSIVE_LEVEL, once PnP knows the device.
fn instance_path(device: WDFDEVICE) -> [u16; sb_ring::control::INSTANCE_TEXT] {
    let mut buf = [0u16; sb_ring::control::INSTANCE_TEXT];
    // SAFETY: `device` is a live WDF device.
    let pdo = unsafe { call_unsafe_wdf_function_binding!(WdfDeviceWdmGetDeviceObject, device) };
    let mut required = 0u32;
    let mut ty = 0u32;
    // Leave the last unit for the NUL whatever Windows writes.
    let size = ((buf.len() - 1) * 2) as u32;
    // SAFETY: `pdo` is this child's PDO, known to PnP (we're in its PrepareHardware, at
    // PASSIVE_LEVEL); `buf` holds `size` bytes; the out-params are valid.
    let status = unsafe {
        IoGetDevicePropertyData(
            pdo,
            &DEVPKEY_DEVICE_INSTANCE_ID,
            LOCALE_NEUTRAL,
            0,
            size,
            buf.as_mut_ptr().cast(),
            &mut required,
            &mut ty,
        )
    };
    if !nt_success(status) || ty != DEVPROP_TYPE_STRING {
        println!("soundboard-vad: instance path not available {status:#010x}");
        return [0; sb_ring::control::INSTANCE_TEXT];
    }
    *buf.last_mut().unwrap_or(&mut 0) = 0;
    buf
}

/// Remove an endpoint child (DESTROY_ENDPOINT), at PASSIVE_LEVEL. Returns at once; ACX then
/// pauses its streams, their ReleaseHardware ends the engine's attachments, and the child's
/// cleanup frees its slot (spike 3).
pub fn destroy_endpoint(root: WDFDEVICE, child: WDFDEVICE) -> NTSTATUS {
    let remove = acx_fn!(AcxDeviceRemoveCircuitDeviceTableIndex as PFN_ACXDEVICEREMOVECIRCUITDEVICE);
    // SAFETY: `root` and `child` are live (the caller holds a reference on `child`); the
    // child was added with AcxDeviceAddCircuitDevice; we're at PASSIVE_LEVEL.
    let status = unsafe { remove(acx_call::globals(), root, child) };
    if !nt_success(status) {
        println!("soundboard-vad: AcxDeviceRemoveCircuitDevice failed {status:#010x}");
    }
    status
}

/// Child ReleaseHardware: remove the circuits and forget the handles at once.
/// After AcxDeviceRemoveCircuit a circuit is deleted; touching it again is the
/// bug that crashed Microsoft's sample.
extern "C" fn evt_child_release_hardware(device: WDFDEVICE, _translated: WDFCMRESLIST) -> NTSTATUS {
    println!("soundboard-vad: child {device:p} ReleaseHardware");
    // SAFETY: every child is created with attributes::<EndpointContext>().
    let ctx: *mut EndpointContext = unsafe { wdf_context::get(device) };
    let status = remove_circuits(device, ctx);
    // The streams are gone with the circuits, so no timer pass uses the engine's rings any
    // more: end the attachments. The engine sees STATUS_DEVICE_REMOVED (a lost device).
    // SAFETY: `ctx` is valid; the slots are only reached through their locks.
    attach::detach_all(unsafe { &*ctx }, wdk_sys::STATUS_DEVICE_REMOVED);
    status
}

/// Remove whichever circuits are added, capture first (the reverse of adding),
/// clearing each handle before its removal. Returns the first failure.
fn remove_circuits(device: WDFDEVICE, ctx: *mut EndpointContext) -> NTSTATUS {
    let remove_circuit = acx_fn!(AcxDeviceRemoveCircuitTableIndex as PFN_ACXDEVICEREMOVECIRCUIT);
    let mut result = STATUS_SUCCESS;
    for flow in [Flow::Capture, Flow::Render] {
        // SAFETY: `ctx` is the device's live context; PnP callbacks are serialized.
        // Clearing the field first means no path can see the handle once it's
        // being removed.
        let circuit = unsafe { core::mem::replace(&mut *circuit_slot(ctx, flow), null_mut()) };
        if circuit.is_null() {
            continue;
        }
        // SAFETY: `circuit` was added to `device` in PrepareHardware and not yet removed.
        let status = unsafe { remove_circuit(acx_call::globals(), device, circuit) };
        if !nt_success(status) {
            println!("soundboard-vad: AcxDeviceRemoveCircuit({flow:?}) failed {status:#010x}");
            if nt_success(result) {
                result = status;
            }
        }
    }
    result
}

/// Where the `flow` circuit's handle lives in the context.
///
/// # Safety
/// `ctx` must be a live EndpointContext (the pointer is only offset, not read).
fn circuit_slot(ctx: *mut EndpointContext, flow: Flow) -> *mut ACXCIRCUIT {
    match flow {
        // SAFETY: field projection of a valid pointer; nothing is read.
        Flow::Render => unsafe { &raw mut (*ctx).render },
        // SAFETY: as above.
        Flow::Capture => unsafe { &raw mut (*ctx).capture },
    }
}

/// EvtCleanupCallback of every child: it's being deleted. Leave the endpoint table (so the
/// engine can't attach to it any more), then end any attachment made meanwhile.
extern "C" fn evt_child_cleanup(object: WDFOBJECT) {
    // SAFETY: registered only on children, which carry an EndpointContext.
    let ctx: *mut EndpointContext = unsafe { wdf_context::get(object) };
    // SAFETY: `ctx` is valid during cleanup.
    let slot = unsafe { (*ctx).slot };
    POOL.unregister(slot, object.cast());
    // SAFETY: as above.
    attach::detach_all(unsafe { &*ctx }, wdk_sys::STATUS_DEVICE_REMOVED);
}

/// EvtDestroyCallback of every child: runs when WDF frees the child, after its
/// circuits and their streams are gone, so nothing can touch the ring any more.
extern "C" fn evt_child_destroy(object: WDFOBJECT) {
    // SAFETY: registered only on children, which carry an EndpointContext.
    let ctx: *mut EndpointContext = unsafe { wdf_context::get(object) };
    // SAFETY: `ctx` is still valid during the destroy callback, and nothing else
    // uses the child now.
    let loopback = unsafe { core::mem::replace(&mut (*ctx).loopback, null_mut()) };
    if !loopback.is_null() {
        // SAFETY: allocated in attach_child with LOOPBACK_TAG, freed once (nulled above).
        unsafe { ExFreePoolWithTag(loopback.cast(), LOOPBACK_TAG) };
    }
}

/// DEVPKEY_Device_FriendlyName on the child PDO, from the name in its context.
fn set_friendly_name(device: WDFDEVICE, ctx: *mut EndpointContext) -> NTSTATUS {
    // SAFETY: `ctx` is the device's live context (caller's guarantee).
    let name = unsafe { &(*ctx).name };
    let len_with_nul = name.iter().position(|&c| c == 0).unwrap_or(NAME_MAX) + 1;
    // Fits: at most (NAME_MAX + 1) * 2 = 128 bytes.
    #[allow(clippy::cast_possible_truncation)]
    let size_bytes = (len_with_nul * 2) as u32;

    // SAFETY: `device` is a live WDF device.
    let pdo = unsafe { call_unsafe_wdf_function_binding!(WdfDeviceWdmGetDeviceObject, device) };

    // SAFETY: `pdo` is this child's PDO, known to PnP (we're in its
    // PrepareHardware, at PASSIVE_LEVEL). The key is 'static. `name` holds
    // `size_bytes` bytes of NUL-terminated UTF-16; the call only reads it.
    let status = unsafe {
        IoSetDevicePropertyData(
            pdo,
            &DEVPKEY_DEVICE_FRIENDLY_NAME,
            LOCALE_NEUTRAL,
            PLUGPLAY_PROPERTY_PERSISTENT,
            DEVPROP_TYPE_STRING,
            size_bytes,
            name.as_ptr().cast_mut().cast(),
        )
    };
    if !nt_success(status) {
        println!("soundboard-vad: IoSetDevicePropertyData(FriendlyName) failed {status:#010x}");
    }
    status
}
