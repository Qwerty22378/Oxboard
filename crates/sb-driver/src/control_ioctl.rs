//! The control device: `\\.\SoundboardControl`, through which the controller creates and
//! destroys endpoints at runtime (milestone D7; ABI in `sb_ring::control`).
//!
//! Every request is `METHOD_BUFFERED` and carries no handles, so the queue does everything,
//! at PASSIVE_LEVEL (creating and removing child devices needs that). Each field is
//! validated with the rules `sb_ring::control` shares with the controller's fake driver.
//!
//! - `GET_INFO`: the ABI version and slot count. The controller's heartbeat: once the root
//!   is going, the purged queue fails it, and the controller lets go of its handle.
//! - `CREATE_ENDPOINT`: reserve the slot, create the child (endpoint.rs), reply with its ID.
//! - `DESTROY_ENDPOINT`: mark it removing and hand it to ACX; its cleanup frees the slot.
//! - `LIST_ENDPOINTS`: every slot that isn't free.
//! - `SET_FALLBACK`: what an endpoint does with no engine attached.

use core::ptr::{self, null_mut};
use core::sync::atomic::AtomicBool;

use sb_ring::control::{
    self, CreateEndpoint, DriverInfo, EndpointId, EndpointInfo, SetFallback, CONTROL_ABI, ID_ANY,
};
use wdk::{nt_success, println};
use wdk_sys::{
    call_unsafe_wdf_function_binding, NTSTATUS, PVOID, STATUS_BUFFER_TOO_SMALL, STATUS_DEVICE_NOT_READY,
    STATUS_INVALID_DEVICE_REQUEST, STATUS_INVALID_PARAMETER, STATUS_SUCCESS, WDFQUEUE, WDFREQUEST,
};

use crate::ctl_device;
use crate::endpoint::{self, EndpointKind};
use crate::pool::{self, FREE, MAX_ENDPOINTS, POOL};

/// Reported in `DriverInfo::driver_version`.
const DRIVER_VERSION: u32 = 1;

/// How the root builds this device (ctl_device.rs).
pub const SPEC: ctl_device::Spec = ctl_device::Spec {
    what: "control",
    nt_name: control::CONTROL_NT_NAME,
    link: control::CONTROL_LINK,
    device_control: Some(evt_io_device_control),
    in_caller_context: None,
    file_cleanup: None, // the controller's handle closing leaves its endpoints (by design)
    request_context: false,
};

/// A name collision was logged already (see `ctl_device::create`).
pub static SAID_COLLISION: AtomicBool = AtomicBool::new(false);

/// The queue, at PASSIVE_LEVEL.
extern "C" fn evt_io_device_control(
    _queue: WDFQUEUE,
    request: WDFREQUEST,
    _out_len: usize,
    _in_len: usize,
    code: u32,
) {
    let (status, written) = match code {
        control::IOCTL_SB_GET_INFO => get_info(request),
        control::IOCTL_SB_LIST_ENDPOINTS => list(request),
        control::IOCTL_SB_CREATE_ENDPOINT => create(request),
        control::IOCTL_SB_DESTROY_ENDPOINT => (destroy(request), 0),
        control::IOCTL_SB_SET_FALLBACK => (set_fallback(request), 0),
        _ => (STATUS_INVALID_DEVICE_REQUEST, 0),
    };
    if !nt_success(status) && code != control::IOCTL_SB_GET_INFO {
        println!("soundboard-vad: control IOCTL {code:#x} refused {status:#010x}");
    }
    // SAFETY: the queue presented the request to us; we complete it once. `written` never
    // exceeds the output buffer (each handler checks).
    unsafe {
        call_unsafe_wdf_function_binding!(WdfRequestCompleteWithInformation, request, status, written as u64)
    };
}

/// The request's input, copied (it's user-controlled), if it's exactly a `T`.
fn input<T: Copy>(request: WDFREQUEST) -> Result<T, NTSTATUS> {
    let mut buf: PVOID = null_mut();
    let mut len = 0usize;
    // SAFETY: `request` is live; `buf` and `len` are valid out-slots.
    let status = unsafe {
        call_unsafe_wdf_function_binding!(WdfRequestRetrieveInputBuffer, request, size_of::<T>(), &mut buf, &mut len)
    };
    if !nt_success(status) {
        return Err(status);
    }
    if len != size_of::<T>() {
        return Err(STATUS_INVALID_PARAMETER);
    }
    // SAFETY: WDF checked the buffer holds `len` = size_of::<T>() bytes; it may be unaligned;
    // T is a plain record of integers, valid for any bits.
    Ok(unsafe { ptr::read_unaligned(buf.cast::<T>()) })
}

/// The request's output buffer, at least `min` bytes: (address, length).
fn output(request: WDFREQUEST, min: usize) -> Result<(*mut u8, usize), NTSTATUS> {
    let mut buf: PVOID = null_mut();
    let mut len = 0usize;
    // SAFETY: as above.
    let status = unsafe {
        call_unsafe_wdf_function_binding!(WdfRequestRetrieveOutputBuffer, request, min, &mut buf, &mut len)
    };
    if !nt_success(status) {
        return Err(status);
    }
    Ok((buf.cast(), len))
}

fn get_info(request: WDFREQUEST) -> (NTSTATUS, usize) {
    let (buf, _) = match output(request, size_of::<DriverInfo>()) {
        Ok(o) => o,
        Err(s) => return (s, 0),
    };
    let info = DriverInfo {
        abi_version: CONTROL_ABI,
        driver_version: DRIVER_VERSION,
        max_endpoints: MAX_ENDPOINTS as u32,
        _reserved: 0,
    };
    // SAFETY: `buf` holds at least size_of::<DriverInfo>() bytes (checked by WDF).
    unsafe { buf.cast::<DriverInfo>().write_unaligned(info) };
    (STATUS_SUCCESS, size_of::<DriverInfo>())
}

/// Every slot that isn't free, by ID, as many as fit the output buffer.
fn list(request: WDFREQUEST) -> (NTSTATUS, usize) {
    // No output buffer at all is fine: zero records.
    let (buf, len) = match output(request, 0) {
        Ok(o) => o,
        Err(STATUS_BUFFER_TOO_SMALL) => return (STATUS_SUCCESS, 0),
        Err(s) => return (s, 0),
    };
    let room = len / size_of::<EndpointInfo>();
    let written = POOL.locked(|slots| {
        let mut n = 0;
        for (id, s) in slots.iter().enumerate().filter(|(_, s)| s.state != FREE) {
            if n == room {
                break;
            }
            let record = EndpointInfo {
                id: id as u32, // < MAX_ENDPOINTS
                kind: s.kind,
                state: s.state,
                fallback: s.fallback,
                name: s.name,
                instance_id: s.instance,
            };
            // SAFETY: record `n` < `room` fits the buffer; METHOD_BUFFERED output is the
            // system buffer (non-paged), fine to write under the spin lock; may be unaligned.
            unsafe { buf.add(n * size_of::<EndpointInfo>()).cast::<EndpointInfo>().write_unaligned(record) };
            n += 1;
        }
        n
    });
    (STATUS_SUCCESS, written * size_of::<EndpointInfo>())
}

/// Validate, reserve the slot, create the child; reply with the ID.
fn create(request: WDFREQUEST) -> (NTSTATUS, usize) {
    let req: CreateEndpoint = match input(request) {
        Ok(r) => r,
        Err(s) => return (s, 0),
    };
    let Some(kind) = EndpointKind::from_control(req.kind) else {
        return (STATUS_INVALID_PARAMETER, 0);
    };
    if !control::fallback_allowed(req.kind, req.fallback)
        || !control::valid_name(&req.name)
        || (req.id != ID_ANY && req.id as usize >= MAX_ENDPOINTS)
    {
        return (STATUS_INVALID_PARAMETER, 0);
    }
    // Check the reply fits before creating anything.
    let (out, _) = match output(request, size_of::<EndpointId>()) {
        Ok(o) => o,
        Err(s) => return (s, 0),
    };
    let root = POOL.root();
    if root.is_null() {
        return (STATUS_DEVICE_NOT_READY, 0);
    }

    let id = match POOL.reserve(req.id, req.kind, req.fallback, &req.name) {
        Ok(id) => id,
        Err(s) => return (s, 0),
    };
    let name = alloc::string::String::from_utf16_lossy(control::text(&req.name));
    let status = endpoint::create_endpoint(root, id, kind, &name, req.fallback);
    if !nt_success(status) {
        POOL.cancel_reservation(id); // the child's cleanup frees it if the child existed
        return (status, 0);
    }
    println!("soundboard-vad: created endpoint {id} ({kind:?}, \"{name}\")");
    // SAFETY: `out` holds at least size_of::<EndpointId>() bytes (checked above).
    unsafe { out.cast::<EndpointId>().write_unaligned(EndpointId { id }) };
    (STATUS_SUCCESS, size_of::<EndpointId>())
}

/// Hand the endpoint to ACX for removal; it's REMOVING until its cleanup frees the slot.
/// Destroying one that's being removed already succeeds (it's on its way).
fn destroy(request: WDFREQUEST) -> NTSTATUS {
    let req: EndpointId = match input(request) {
        Ok(r) => r,
        Err(s) => return s,
    };
    let root = POOL.root();
    if root.is_null() {
        return STATUS_DEVICE_NOT_READY;
    }
    let child = match POOL.begin_destroy(req.id) {
        Ok(Some(child)) => child,
        Ok(None) => return STATUS_SUCCESS,
        Err(s) => return s,
    };
    let status = endpoint::destroy_endpoint(root, child);
    if nt_success(status) {
        println!("soundboard-vad: destroying endpoint {}", req.id);
    } else {
        POOL.abort_destroy(req.id, child);
    }
    pool::release_child(child);
    status
}

fn set_fallback(request: WDFREQUEST) -> NTSTATUS {
    match input::<SetFallback>(request) {
        Ok(req) => POOL.set_fallback(req.id, req.fallback),
        Err(s) => s,
    }
}
