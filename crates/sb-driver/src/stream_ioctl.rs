//! The stream device: `\\.\SoundboardStream`, a WDF control device next to the ACX root
//! device, through which the engine attaches its rings (driver notes, "Control devices",
//! spike 2). ACX owns the root device's request dispatch, so user mode never talks to that.
//!
//! - SYSTEM and Administrators only (`STREAM_SDDL`): it hands out kernel-locked memory and
//!   kernel-signaled events. Exclusive: one engine host at a time.
//! - `IOCTL_SB_ATTACH_BUFFER` starts in `EvtIoInCallerContext`, in the engine's thread and
//!   process: that's where its event handle means something, so the input is read and the
//!   event referenced there. The rest happens once the queue presents it (only a request
//!   from a queue can be marked cancelable): the ring is mapped and validated, and the
//!   attachment installed and held (attach.rs). The queue is parallel and we enqueue at
//!   PASSIVE_LEVEL, so it's presented at once, in the same call: a refusal is complete before
//!   `DeviceIoControl` returns. (The call itself may still say `ERROR_IO_PENDING`: WDF pends
//!   every request it passes through `EvtIoInCallerContext`. See `sb_ring::ioctl`.)
//! - Everything else goes straight to the queue: `IOCTL_SB_DETACH`, or
//!   `STATUS_INVALID_DEVICE_REQUEST`.
//! - The engine's handle closing (exit or crash) ends its attachments (`EvtFileCleanup`).
//!
//! Lifetime: created in the root's DeviceAdd, its queue purged in the root's ReleaseHardware,
//! deleted in the root's cleanup callback; without that delete the driver can't unload.

use core::ptr::{self, null_mut};

use sb_ring::ioctl::{AttachBuffer, Detach, Direction, IOCTL_SB_ATTACH_BUFFER, IOCTL_SB_DETACH};
use sb_ring::{Consumer, Producer};
use wdk::{nt_success, println};
use wdk_sys::{
    call_unsafe_wdf_function_binding,
    ntddk::{MmMapLockedPagesSpecifyCache, ObReferenceObjectByHandle},
    EVENT_MODIFY_STATE, HANDLE, MdlMappingNoExecute, NTSTATUS, PMDL, POBJECT_TYPE, PVOID,
    STATUS_INSUFFICIENT_RESOURCES, STATUS_INVALID_DEVICE_REQUEST, STATUS_INVALID_PARAMETER, STATUS_NOT_FOUND,
    STATUS_PENDING, STATUS_SUCCESS, WDFDEVICE, WDFDRIVER, WDFFILEOBJECT, WDFQUEUE, WDFREQUEST,
    WDF_NO_OBJECT_ATTRIBUTES, _MEMORY_CACHING_TYPE, _MM_PAGE_PRIORITY, _WDF_EXECUTION_LEVEL,
    _WDF_REQUEST_TYPE, _WDF_TRI_STATE,
};

use crate::attach::{
    self, MAX_ENDPOINTS, RequestContext, RingSide, TABLE, direction_from_u32, flow_of, slot_index,
};
use crate::endpoint::EndpointContext;
use crate::ustr::OwnedUnicode;
use crate::{wdf_context, wdf_init};

/// SYSTEM (the service) and Administrators (dev and test tools) only. Never Everyone: whoever
/// holds this device gets kernel-locked memory and kernel-signaled events.
const STREAM_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)";

unsafe extern "C" {
    /// The import-table slot of ntoskrnl's `ExEventObjectType` (a `POBJECT_TYPE *` variable).
    /// Declared by hand: a data import has no thunk, so the plain symbol doesn't link.
    #[link_name = "__imp_ExEventObjectType"]
    static IMP_EX_EVENT_OBJECT_TYPE: *const *mut POBJECT_TYPE;
}

/// `*ExEventObjectType`: the object type of events.
fn event_object_type() -> POBJECT_TYPE {
    // SAFETY: the loader fills the import slot before DriverEntry; it points at ntoskrnl's
    // variable, which points at the (permanent) event object type.
    unsafe { **IMP_EX_EVENT_OBJECT_TYPE }
}

/// Create the stream device. A failure is logged and leaves the root without one (the
/// engine then can't attach); a name collision means a second root device instance.
pub fn create(driver: WDFDRIVER) -> Option<WDFDEVICE> {
    match create_inner(driver) {
        Ok(device) => {
            println!("soundboard-vad: stream device {} ready", sb_ring::ioctl::STREAM_PATH);
            Some(device)
        }
        Err(status) => {
            // A collision repeats every second while the previous root's device lingers:
            // say it once.
            static SAID_COLLISION: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
            let collision = status == wdk_sys::STATUS_OBJECT_NAME_COLLISION;
            if !collision || !SAID_COLLISION.swap(true, core::sync::atomic::Ordering::Relaxed) {
                println!("soundboard-vad: stream device not created: {status:#010x} (retrying)");
            }
            None
        }
    }
}

fn create_inner(driver: WDFDRIVER) -> Result<WDFDEVICE, NTSTATUS> {
    let (Some(sddl), Some(name), Some(link)) = (
        OwnedUnicode::new(STREAM_SDDL),
        OwnedUnicode::new(sb_ring::ioctl::STREAM_NT_NAME),
        OwnedUnicode::new(sb_ring::ioctl::STREAM_LINK),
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
    // SAFETY: `init` is live. One open handle at a time: one engine host.
    unsafe { call_unsafe_wdf_function_binding!(WdfDeviceInitSetExclusive, init, 1) };
    // SAFETY: as above; the callback is a 'static fn.
    unsafe {
        call_unsafe_wdf_function_binding!(WdfDeviceInitSetIoInCallerContextCallback, init, Some(evt_in_caller_context));
    }
    let mut file_cfg = wdf_init::fileobject_config(None, None, Some(evt_file_cleanup));
    // SAFETY: `init` is live; `file_cfg` is initialized (WDF copies it).
    unsafe {
        call_unsafe_wdf_function_binding!(
            WdfDeviceInitSetFileObjectConfig,
            init,
            &mut file_cfg,
            WDF_NO_OBJECT_ATTRIBUTES
        );
    }
    let mut request_attrs = wdf_context::attributes::<RequestContext>();
    // SAFETY: as above.
    unsafe { call_unsafe_wdf_function_binding!(WdfDeviceInitSetRequestAttributes, init, &mut request_attrs) };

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
    queue_cfg.EvtIoDeviceControl = Some(evt_io_device_control);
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

/// Delete the stream device (the root's cleanup callback, at PASSIVE_LEVEL). If the engine
/// still has it open, it lingers until the handle closes, and so does the driver.
pub fn delete(device: WDFDEVICE) {
    // SAFETY: `device` is our control device, deleted once.
    unsafe { call_unsafe_wdf_function_binding!(WdfObjectDelete, device.cast()) };
}

/// Fail queued and future queued requests (the root is going away). ATTACHes don't use the
/// queue: by then their endpoints are gone, so they fail with STATUS_NOT_FOUND.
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

/// EvtIoInCallerContext: in the engine's thread. ATTACH_BUFFER takes what only makes sense
/// here (its event handle), then every request goes to the queue.
extern "C" fn evt_in_caller_context(device: WDFDEVICE, request: WDFREQUEST) {
    let mut params = wdf_init::request_parameters();
    // SAFETY: `request` is live; `params` is initialized with its Size.
    unsafe { call_unsafe_wdf_function_binding!(WdfRequestGetParameters, request, &mut params) };
    // SAFETY: the DeviceIoControl member is the one in use for a device-control request.
    let is_attach = params.Type == _WDF_REQUEST_TYPE::WdfRequestTypeDeviceControl
        && unsafe { params.Parameters.DeviceIoControl.IoControlCode } == IOCTL_SB_ATTACH_BUFFER;

    if is_attach {
        let status = attach_in_caller_context(request);
        if !nt_success(status) {
            println!("soundboard-vad: ATTACH_BUFFER refused {status:#010x}");
            attach::finish(request, status); // releases the event if it was referenced
            return;
        }
    }

    // SAFETY: `device` and `request` are live; the request is ours to forward.
    let status = unsafe { call_unsafe_wdf_function_binding!(WdfDeviceEnqueueRequest, device, request) };
    if !nt_success(status) {
        // SAFETY: enqueuing failed, so we still own the request.
        unsafe { call_unsafe_wdf_function_binding!(WdfRequestComplete, request, status) };
    }
}

/// ATTACH_BUFFER, part 1 (in the engine's thread): copy the input, check what can be checked
/// without the endpoint, and reference the engine's event. Stores it all in the request's
/// context for part 2.
fn attach_in_caller_context(request: WDFREQUEST) -> NTSTATUS {
    // SAFETY: every request on this device carries a zero-filled RequestContext; the
    // request is ours (not queued yet).
    let rc = unsafe { &mut *wdf_context::get::<RequestContext, _>(request) };

    // The input, copied: it's user-controlled memory.
    let mut buf: PVOID = null_mut();
    // SAFETY: `request` is live; `buf` is a valid out-slot; the length out-param is optional.
    let status = unsafe {
        call_unsafe_wdf_function_binding!(
            WdfRequestRetrieveInputBuffer,
            request,
            size_of::<AttachBuffer>(),
            &mut buf,
            null_mut()
        )
    };
    if !nt_success(status) {
        return status;
    }
    // SAFETY: WDF checked the buffer holds at least an AttachBuffer; it may be unaligned.
    let input = unsafe { ptr::read_unaligned(buf.cast::<AttachBuffer>()) };
    if direction_from_u32(input.direction).is_none() {
        return STATUS_INVALID_PARAMETER;
    }
    if input.endpoint_id as usize >= MAX_ENDPOINTS {
        return STATUS_NOT_FOUND;
    }

    // The engine's event, with the engine's access rights (UserMode).
    let mut event: PVOID = null_mut();
    // SAFETY: we're in the caller's process (in-caller-context), at PASSIVE_LEVEL; `event`
    // is a valid out-slot. Fails cleanly for a bad handle or a non-event object.
    let status = unsafe {
        ObReferenceObjectByHandle(
            input.event as usize as HANDLE,
            EVENT_MODIFY_STATE,
            event_object_type(),
            1, // UserMode
            &mut event,
            null_mut(),
        )
    };
    if !nt_success(status) {
        return status;
    }
    rc.event = event.cast(); // finish() dereferences it from now on
    rc.endpoint_id = input.endpoint_id;
    rc.direction = input.direction;
    STATUS_SUCCESS
}

/// ATTACH_BUFFER, part 2 (presented by the queue): map and validate the ring, find the
/// endpoint, install and hold. `STATUS_PENDING` = attached; anything else is the status to
/// complete it with (its context releases what was taken).
fn attach_from_queue(request: WDFREQUEST) -> NTSTATUS {
    // SAFETY: as above; part 1 filled it.
    let rc = unsafe { &mut *wdf_context::get::<RequestContext, _>(request) };
    let Some(direction) = direction_from_u32(rc.direction) else {
        return STATUS_INVALID_PARAMETER; // part 1 didn't run (can't happen: it's the only way in)
    };
    if rc.event.is_null() {
        return STATUS_INVALID_PARAMETER;
    }
    let event = rc.event;
    let endpoint_id = rc.endpoint_id as usize;

    // The ring: METHOD_OUT_DIRECT, so the I/O manager locked it and built the MDL.
    let mut mdl: PMDL = null_mut();
    // SAFETY: `request` is live; `mdl` is a valid out-slot.
    let status = unsafe { call_unsafe_wdf_function_binding!(WdfRequestRetrieveOutputWdmMdl, request, &mut mdl) };
    if !nt_success(status) {
        return status; // no output buffer: STATUS_BUFFER_TOO_SMALL
    }
    // SAFETY: the MDL is the request's, valid while we hold the request.
    if !unsafe { (*mdl).Next }.is_null() {
        return STATUS_INVALID_PARAMETER;
    }
    // SAFETY: as above.
    let Some(va) = (unsafe { system_address(mdl) }) else {
        return STATUS_INSUFFICIENT_RESOURCES;
    };
    // SAFETY: as above.
    let len = unsafe { (*mdl).ByteCount } as usize;
    // Validate and snapshot the header. Nothing in it is read again: the engine can rewrite
    // it at any time; Producer/Consumer clamp every index they read.
    // SAFETY: `va` maps `len` locked bytes, valid until the request completes, which only
    // happens after the attachment is taken out of its slot.
    let layout = match unsafe { sb_ring::attach(va, len) } {
        Ok(l) => l,
        Err(e) => {
            println!("soundboard-vad: ATTACH_BUFFER ring rejected: {e:?}");
            return STATUS_INVALID_PARAMETER;
        }
    };
    // The driver produces what apps render, and consumes what apps capture.
    let side = match direction {
        Direction::FromApps => RingSide::Produce(Producer::new(layout)),
        Direction::ToApps => RingSide::Consume(Consumer::new(layout)),
    };

    // The endpoint, then install (and mark cancelable) under the slot lock.
    // SAFETY: `request` is live.
    let file = unsafe { call_unsafe_wdf_function_binding!(WdfRequestGetFileObject, request) };
    let rc_ptr: *mut RequestContext = rc;
    let status = TABLE.locked(|children| {
        let child = children[endpoint_id];
        if child.is_null() {
            return STATUS_NOT_FOUND;
        }
        // SAFETY: registered children are alive while registered (we hold the table lock).
        let ep = unsafe { &*wdf_context::get::<EndpointContext, _>(child) };
        let flow = flow_of(direction);
        if !ep.kind.has(flow) {
            return STATUS_INVALID_PARAMETER; // a speaker has no capture half, a mic no render half
        }
        // Keep the child alive while the request is held; finish() drops it.
        // SAFETY: `child` is live (see above).
        unsafe {
            call_unsafe_wdf_function_binding!(
                WdfObjectReferenceActual,
                child.cast(),
                null_mut(),
                line!() as i32,
                c"stream_ioctl.rs".as_ptr().cast_mut()
            );
        }
        // SAFETY: `rc_ptr` is this request's context (no other reference is in use now).
        unsafe { (*rc_ptr).child = child };
        ep.attach[slot_index(flow)].install(request, file, event, side, || {
            // SAFETY: `request` came from our queue; the cancel routine is a 'static fn.
            // Allowed at DISPATCH_LEVEL; if the request is already cancelled this fails and
            // calls nothing.
            unsafe {
                call_unsafe_wdf_function_binding!(WdfRequestMarkCancelableEx, request, Some(attach::evt_attach_cancel))
            }
        })
    });
    if status == STATUS_SUCCESS {
        STATUS_PENDING
    } else {
        status // STATUS_NOT_FOUND, STATUS_INVALID_PARAMETER, STATUS_DEVICE_BUSY, STATUS_CANCELLED
    }
}

/// `MmGetSystemAddressForMdlSafe(mdl, NormalPagePriority | MdlMappingNoExecute)`: a
/// FORCEINLINE function in wdm.h, so ported. The mapping goes away when the I/O manager
/// unlocks the pages (the request completing).
///
/// # Safety
/// `mdl` must describe locked pages (here: a direct-I/O request's MDL).
unsafe fn system_address(mdl: PMDL) -> Option<*mut u8> {
    const MDL_MAPPED_TO_SYSTEM_VA: i16 = 0x0001;
    const MDL_SOURCE_IS_NONPAGED_POOL: i16 = 0x0004;
    // SAFETY: caller's guarantee.
    let va = unsafe {
        if (*mdl).MdlFlags & (MDL_MAPPED_TO_SYSTEM_VA | MDL_SOURCE_IS_NONPAGED_POOL) != 0 {
            (*mdl).MappedSystemVa
        } else {
            MmMapLockedPagesSpecifyCache(
                mdl,
                0, // KernelMode
                _MEMORY_CACHING_TYPE::MmCached,
                null_mut(),
                0, // BugCheckOnFailure = FALSE: return null instead
                _MM_PAGE_PRIORITY::NormalPagePriority as u32 | MdlMappingNoExecute,
            )
        }
    };
    (!va.is_null()).then_some(va.cast())
}

/// The queue, at PASSIVE_LEVEL: ATTACH (part 2) and DETACH.
extern "C" fn evt_io_device_control(
    _queue: WDFQUEUE,
    request: WDFREQUEST,
    _out_len: usize,
    _in_len: usize,
    code: u32,
) {
    if code == IOCTL_SB_ATTACH_BUFFER {
        let status = attach_from_queue(request);
        if status != STATUS_PENDING {
            println!("soundboard-vad: ATTACH_BUFFER refused {status:#010x}");
            attach::finish(request, status);
        }
        return; // held: completed when the attachment ends
    }
    let status = match code {
        IOCTL_SB_DETACH => detach_request(request),
        _ => STATUS_INVALID_DEVICE_REQUEST,
    };
    // SAFETY: the queue presented the request to us; we complete it once.
    unsafe { call_unsafe_wdf_function_binding!(WdfRequestComplete, request, status) };
}

/// End one half's attachment, if this handle made it. The held ATTACH completes with
/// success first, then this request.
fn detach_request(request: WDFREQUEST) -> NTSTATUS {
    let mut buf: PVOID = null_mut();
    // SAFETY: as in attach_request.
    let status = unsafe {
        call_unsafe_wdf_function_binding!(WdfRequestRetrieveInputBuffer, request, size_of::<Detach>(), &mut buf, null_mut())
    };
    if !nt_success(status) {
        return status;
    }
    // SAFETY: WDF checked the length; it may be unaligned.
    let input = unsafe { ptr::read_unaligned(buf.cast::<Detach>()) };
    let Some(direction) = direction_from_u32(input.direction) else {
        return STATUS_INVALID_PARAMETER;
    };
    // SAFETY: `request` is live.
    let file = unsafe { call_unsafe_wdf_function_binding!(WdfRequestGetFileObject, request) };
    let held = TABLE.locked(|children| {
        let child = *children.get(input.endpoint_id as usize)?;
        if child.is_null() {
            return None;
        }
        // SAFETY: registered children are alive (table lock held).
        let ep = unsafe { &*wdf_context::get::<EndpointContext, _>(child) };
        ep.attach[slot_index(flow_of(direction))].take_if_file(file)
    });
    match held {
        Some(attached) => {
            attach::complete_held(attached, STATUS_SUCCESS);
            STATUS_SUCCESS
        }
        None => STATUS_NOT_FOUND,
    }
}

/// EvtFileCleanup: the engine's handle closed (it exited or crashed). End everything it
/// attached, so its pages are unlocked and the endpoints fall back.
extern "C" fn evt_file_cleanup(file: WDFFILEOBJECT) {
    let mut taken = [null_mut(); MAX_ENDPOINTS * 2];
    let mut n = 0;
    TABLE.locked(|children| {
        for &child in children.iter().filter(|c| !c.is_null()) {
            // SAFETY: registered children are alive (table lock held).
            let ep = unsafe { &*wdf_context::get::<EndpointContext, _>(child) };
            for slot in &ep.attach {
                if let Some(request) = slot.take_if_file(file) {
                    taken[n] = request;
                    n += 1;
                }
            }
        }
    });
    for &request in &taken[..n] {
        attach::complete_held(request, wdk_sys::STATUS_CANCELLED);
    }
    if n > 0 {
        println!("soundboard-vad: engine handle closed: {n} attachment(s) ended");
    }
}
