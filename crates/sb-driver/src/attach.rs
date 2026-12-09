//! Engine attachments: which endpoint halves the engine has attached a ring to, and the
//! one way an attachment ends.
//!
//! An attachment *is* a held `IOCTL_SB_ATTACH_BUFFER` request (driver notes, "Shared
//! memory"): the I/O manager locked the engine's ring for it and unlocks it when the request
//! completes. So the rule everything here keeps is:
//!
//! 1. take the attachment out of its slot, under the slot's spin lock: from then on no timer
//!    pass can touch the ring (passes only touch it while holding that lock);
//! 2. only then complete the request (which unlocks the pages) and drop the references.
//!
//! Whoever *takes* an attachment out of its slot completes its request; the cancel routine
//! is the one exception, see [`complete_held`]. Everything that ends an attachment goes
//! through here: DETACH, cancel (`CancelIoEx`, thread exit), the engine's handle closing
//! (`EvtFileCleanup`), and the endpoint going away (`STATUS_DEVICE_REMOVED`).
//!
//! Locks: the [`TABLE`] lock, then a slot lock, never the reverse. The cancel routine only
//! takes a slot lock.

use core::{
    cell::UnsafeCell,
    mem::MaybeUninit,
    ptr::{self, null_mut},
};

use sb_ring::ioctl::Direction;
use sb_ring::{Consumer, Producer};
use wdk_sys::{
    call_unsafe_wdf_function_binding,
    ntddk::{KeAcquireSpinLockRaiseToDpc, KeReleaseSpinLock, KeSetEvent, ObfDereferenceObject},
    IO_NO_INCREMENT, KSPIN_LOCK, NTSTATUS, PRKEVENT, STATUS_DEVICE_BUSY, STATUS_CANCELLED, STATUS_SUCCESS, WDFDEVICE,
    WDFFILEOBJECT, WDFREQUEST,
};

use crate::circuit::Flow;
use crate::endpoint::EndpointContext;
use crate::wdf_context;

/// How many endpoint IDs exist (`sb_ring::control::MAX_ENDPOINTS`). ID = slot until D7.
pub const MAX_ENDPOINTS: usize = sb_ring::control::MAX_ENDPOINTS;

/// `Direction` as the u32 user mode sent, validated.
#[must_use]
pub const fn direction_from_u32(v: u32) -> Option<Direction> {
    match v {
        1 => Some(Direction::FromApps),
        2 => Some(Direction::ToApps),
        _ => None,
    }
}

/// Apps render into the endpoint = its render circuit; apps capture = its capture circuit.
#[must_use]
pub const fn flow_of(d: Direction) -> Flow {
    match d {
        Direction::FromApps => Flow::Render,
        Direction::ToApps => Flow::Capture,
    }
}

/// Index into `EndpointContext::attach`.
#[must_use]
pub const fn slot_index(flow: Flow) -> usize {
    match flow {
        Flow::Render => 0,
        Flow::Capture => 1,
    }
}

/// The driver's side of an attached ring: it produces what apps render, and consumes what
/// apps will capture.
pub enum RingSide {
    Produce(Producer),
    Consume(Consumer),
}

/// What a slot holds while attached. `side` is initialized iff `request` isn't null.
struct SlotState {
    request: WDFREQUEST,
    file: WDFFILEOBJECT,
    event: PRKEVENT,
    side: MaybeUninit<RingSide>,
}

/// One half of an endpoint (render or capture): empty, or attached. Lives in the zero-filled
/// `EndpointContext`, and all-zero is an empty slot with an initialized spin lock.
pub struct AttachSlot {
    lock: UnsafeCell<KSPIN_LOCK>,
    state: UnsafeCell<SlotState>,
}

impl AttachSlot {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            lock: UnsafeCell::new(0),
            state: UnsafeCell::new(SlotState {
                request: null_mut(),
                file: null_mut(),
                event: null_mut(),
                side: MaybeUninit::uninit(),
            }),
        }
    }

    fn locked<R>(&self, f: impl FnOnce(&mut SlotState) -> R) -> R {
        // SAFETY: `lock` is a valid spin lock living as long as the slot; UnsafeCell makes
        // the kernel writing to it through `&self` sound.
        let irql = unsafe { KeAcquireSpinLockRaiseToDpc(self.lock.get()) };
        // SAFETY: we hold the lock, and all access to `state` goes through here.
        let r = f(unsafe { &mut *self.state.get() });
        // SAFETY: acquired above, at `irql`.
        unsafe { KeReleaseSpinLock(self.lock.get(), irql) };
        r
    }

    /// The timer pass: if attached, run `f` on the ring and signal the engine's event, all
    /// under the lock (so the attachment can't end halfway). False if not attached.
    pub fn pass(&self, f: impl FnOnce(&mut RingSide)) -> bool {
        self.locked(|s| {
            if s.request.is_null() {
                return false;
            }
            // SAFETY: initialized while `request` is set.
            f(unsafe { s.side.assume_init_mut() });
            // SAFETY: the event is referenced for as long as the attachment exists; signaling
            // is allowed at DISPATCH_LEVEL with Wait = FALSE.
            unsafe { KeSetEvent(s.event, IO_NO_INCREMENT as i32, 0) };
            true
        })
    }

    /// Install an attachment, calling `mark_cancelable` under the lock first. Marking under
    /// the lock means a cancel routine that fires right away waits for the lock, and then
    /// finds the attachment installed. Returns `STATUS_DEVICE_BUSY` if this half is attached already.
    pub fn install(
        &self,
        request: WDFREQUEST,
        file: WDFFILEOBJECT,
        event: PRKEVENT,
        side: RingSide,
        mark_cancelable: impl FnOnce() -> NTSTATUS,
    ) -> NTSTATUS {
        self.locked(|s| {
            if !s.request.is_null() {
                return STATUS_DEVICE_BUSY;
            }
            let status = mark_cancelable();
            if status != STATUS_SUCCESS {
                return status;
            }
            s.request = request;
            s.file = file;
            s.event = event;
            s.side = MaybeUninit::new(side);
            STATUS_SUCCESS
        })
    }

    /// Take the attachment out if `keep` says so. Returns its request; the caller completes it.
    fn take_where(&self, keep: impl FnOnce(&SlotState) -> bool) -> Option<WDFREQUEST> {
        self.locked(|s| {
            if s.request.is_null() || !keep(s) {
                return None;
            }
            let request = core::mem::replace(&mut s.request, null_mut());
            s.file = null_mut();
            s.event = null_mut();
            // Producer/Consumer own nothing (no Drop): forgetting the value is enough.
            s.side = MaybeUninit::uninit();
            Some(request)
        })
    }

    /// Take whatever is attached.
    pub fn take(&self) -> Option<WDFREQUEST> {
        self.take_where(|_| true)
    }

    /// Take the attachment only if it's `request`'s (a cancel routine for an old request
    /// must not end a newer attachment).
    pub fn take_if_request(&self, request: WDFREQUEST) -> bool {
        self.take_where(|s| s.request == request).is_some()
    }

    /// Take the attachment only if it was made through `file`.
    pub fn take_if_file(&self, file: WDFFILEOBJECT) -> Option<WDFREQUEST> {
        self.take_where(|s| s.file == file)
    }

    /// Run `f` on the ring if attached, without signaling (e.g. dropping a stale backlog
    /// when a capture stream starts).
    pub fn with_side(&self, f: impl FnOnce(&mut RingSide)) {
        self.locked(|s| {
            if !s.request.is_null() {
                // SAFETY: initialized while `request` is set.
                f(unsafe { s.side.assume_init_mut() });
            }
        });
    }
}

/// Context on every request of the stream device. For a held ATTACH_BUFFER: what its
/// completion must release. Filled in as the references are taken, so a failure halfway
/// releases exactly what was taken.
pub struct RequestContext {
    /// The endpoint child, referenced (`WdfObjectReference`) while attached.
    pub child: WDFDEVICE,
    /// The endpoint ID the engine asked for (checked < MAX_ENDPOINTS).
    pub endpoint_id: u32,
    /// `Direction` as u32, validated.
    pub direction: u32,
    /// The engine's event, referenced (`ObReferenceObjectByHandle`).
    pub event: PRKEVENT,
}
wdf_context!(RequestContext);

/// Release what `request`'s context holds and complete it. For a request we own outright
/// (never marked cancelable, or unmarked successfully, or in its cancel routine).
pub fn finish(request: WDFREQUEST, status: NTSTATUS) {
    // SAFETY: every request of the stream device carries a RequestContext (its request
    // attributes); we own the request, so nothing else touches the context.
    let rc = unsafe { &mut *wdf_context::get::<RequestContext, _>(request) };
    let event = core::mem::replace(&mut rc.event, null_mut());
    if !event.is_null() {
        // SAFETY: referenced once in the attach path, dereferenced once here.
        unsafe { ObfDereferenceObject(event.cast()) };
    }
    let child = core::mem::replace(&mut rc.child, null_mut());
    if !child.is_null() {
        // SAFETY: referenced once in the attach path (null tag), dereferenced once here.
        unsafe {
            call_unsafe_wdf_function_binding!(
                WdfObjectDereferenceActual,
                child.cast(),
                ptr::null_mut(),
                line!() as i32,
                c"attach.rs".as_ptr().cast_mut(),
            );
        }
    }
    // SAFETY: we own `request` and complete it once.
    unsafe { call_unsafe_wdf_function_binding!(WdfRequestComplete, request, status) };
}

/// Complete a held (cancelable) ATTACH_BUFFER request that was just taken out of its slot.
/// If it's being cancelled at the same moment, its cancel routine completes it instead.
pub fn complete_held(request: WDFREQUEST, status: NTSTATUS) {
    // SAFETY: `request` was marked cancelable when it was installed, and is still ours.
    let unmark = unsafe { call_unsafe_wdf_function_binding!(WdfRequestUnmarkCancelable, request) };
    if unmark == STATUS_CANCELLED {
        return; // evt_attach_cancel is running or about to: it finishes the request.
    }
    finish(request, status);
}

/// EvtRequestCancel of a held ATTACH_BUFFER: the engine called `CancelIoEx`, or its thread
/// or process went away. End the attachment (if it's still this request's), then complete.
pub extern "C" fn evt_attach_cancel(request: WDFREQUEST) {
    // SAFETY: as in `finish`; the cancel routine owns the request.
    let rc = unsafe { &*wdf_context::get::<RequestContext, _>(request) };
    if let Some(direction) = direction_from_u32(rc.direction)
        && !rc.child.is_null()
    {
        // SAFETY: the child is referenced while the request is held, so its context is valid.
        let ep = unsafe { &*wdf_context::get::<EndpointContext, _>(rc.child) };
        ep.attach[slot_index(flow_of(direction))].take_if_request(request);
    }
    finish(request, STATUS_CANCELLED);
}

/// End both halves' attachments of an endpoint with `status` (it's going away).
pub fn detach_all(ep: &EndpointContext, status: NTSTATUS) {
    for slot in &ep.attach {
        if let Some(request) = slot.take() {
            complete_held(request, status);
        }
    }
}

/// The endpoint IDs the engine can name, to their child devices. ID = slot until D7.
/// A child is registered right after it's created and unregistered in its cleanup callback,
/// before its memory can go; lookups happen under the lock, so a registered child is alive.
pub struct EndpointTable {
    lock: UnsafeCell<KSPIN_LOCK>,
    children: UnsafeCell<[WDFDEVICE; MAX_ENDPOINTS]>,
}

// SAFETY: every access to `children` holds `lock`.
unsafe impl Sync for EndpointTable {}

pub static TABLE: EndpointTable = EndpointTable {
    lock: UnsafeCell::new(0),
    children: UnsafeCell::new([null_mut(); MAX_ENDPOINTS]),
};

impl EndpointTable {
    /// Run `f` on the table, under its spin lock (at DISPATCH_LEVEL meanwhile).
    pub fn locked<R>(&self, f: impl FnOnce(&mut [WDFDEVICE; MAX_ENDPOINTS]) -> R) -> R {
        // SAFETY: as in AttachSlot::locked; the static lives forever.
        let irql = unsafe { KeAcquireSpinLockRaiseToDpc(self.lock.get()) };
        // SAFETY: we hold the lock.
        let r = f(unsafe { &mut *self.children.get() });
        // SAFETY: acquired above, at `irql`.
        unsafe { KeReleaseSpinLock(self.lock.get(), irql) };
        r
    }

    /// Register `child` under `id`. `STATUS_DEVICE_BUSY` if the ID is taken.
    pub fn register(&self, id: u32, child: WDFDEVICE) -> NTSTATUS {
        self.locked(|c| match c.get_mut(id as usize) {
            Some(e) if e.is_null() => {
                *e = child;
                STATUS_SUCCESS
            }
            Some(_) => STATUS_DEVICE_BUSY,
            None => wdk_sys::STATUS_INVALID_PARAMETER,
        })
    }

    /// Forget `child` (only if it's the one registered under `id`).
    pub fn unregister(&self, id: u32, child: WDFDEVICE) {
        self.locked(|c| {
            if let Some(e) = c.get_mut(id as usize)
                && *e == child
            {
                *e = null_mut();
            }
        });
    }
}
