//! The driver's endpoints, by slot (= endpoint ID = the child's device instance ID). D7: the
//! controller creates and destroys them at runtime (control_ioctl.rs); nothing exists at boot.
//!
//! A slot's state (`sb_ring::control::STATE_*`, or [`FREE`]):
//!
//! | Transition | Where |
//! |---|---|
//! | FREE → CREATING | `CREATE_ENDPOINT` reserves it ([`Pool::reserve`]), then creates the child outside the lock |
//! | (child set) | `endpoint::attach_child`, once the child device exists ([`Pool::set_child`]) |
//! | CREATING → READY | the child's PrepareHardware, circuits up ([`Pool::mark_ready`]) |
//! | READY → REMOVING | `DESTROY_ENDPOINT` ([`Pool::begin_destroy`]); ACX is called outside the lock |
//! | → FREE | the child's cleanup callback ([`Pool::unregister`]), or a create that failed before the child existed ([`Pool::cancel_reservation`]) |
//!
//! Everything is under one spin lock, so the engine's attach (stream_ioctl.rs) and the
//! controller's requests see consistent slots. A slot's child is alive while it's set: it's
//! cleared in the child's cleanup callback, before the child's memory can go.
//!
//! Name, kind, fallback and instance ID are copies kept here, so listing never touches a
//! child.

use core::cell::UnsafeCell;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicPtr, Ordering};

use sb_ring::control::{self, ID_ANY, INSTANCE_TEXT, TEXT};
use wdk_sys::{
    call_unsafe_wdf_function_binding,
    ntddk::{KeAcquireSpinLockRaiseToDpc, KeReleaseSpinLock},
    KSPIN_LOCK, NTSTATUS, STATUS_DEVICE_BUSY, STATUS_INSUFFICIENT_RESOURCES, STATUS_INVALID_PARAMETER,
    STATUS_NOT_FOUND, STATUS_SUCCESS, WDFDEVICE, WDFDEVICE__,
};

use crate::endpoint::EndpointContext;
use crate::wdf_context;

/// Slots: endpoint IDs are `0..MAX_ENDPOINTS`.
pub const MAX_ENDPOINTS: usize = control::MAX_ENDPOINTS;
/// A slot with no endpoint (not in `LIST_ENDPOINTS`).
pub const FREE: u32 = 0;

#[derive(Clone, Copy)]
pub struct Slot {
    /// [`FREE`] or `control::STATE_*`.
    pub state: u32,
    /// The child device; null until it exists. Alive while set.
    pub child: WDFDEVICE,
    /// `control::KIND_*`.
    pub kind: u32,
    /// `control::FALLBACK_*`.
    pub fallback: u32,
    /// NUL-terminated UTF-16.
    pub name: [u16; TEXT],
    /// The child's device instance path, NUL-terminated; empty until READY.
    pub instance: [u16; INSTANCE_TEXT],
}

impl Slot {
    const EMPTY: Slot = Slot {
        state: FREE,
        child: null_mut(),
        kind: 0,
        fallback: control::FALLBACK_SILENCE,
        name: [0; TEXT],
        instance: [0; INSTANCE_TEXT],
    };

    /// The child, if the engine may attach to it (not being removed).
    pub fn live_child(&self) -> Option<WDFDEVICE> {
        (!self.child.is_null() && self.state != control::STATE_REMOVING).then_some(self.child)
    }
}

pub struct Pool {
    lock: UnsafeCell<KSPIN_LOCK>,
    slots: UnsafeCell<[Slot; MAX_ENDPOINTS]>,
    /// The root device children are created under; null while there's none.
    root: AtomicPtr<WDFDEVICE__>,
}

// SAFETY: every access to `slots` holds `lock`; `root` is atomic.
unsafe impl Sync for Pool {}

pub static POOL: Pool = Pool {
    lock: UnsafeCell::new(0),
    slots: UnsafeCell::new([Slot::EMPTY; MAX_ENDPOINTS]),
    root: AtomicPtr::new(null_mut()),
};

impl Pool {
    /// Run `f` on the slots, under the spin lock (at DISPATCH_LEVEL meanwhile).
    pub fn locked<R>(&self, f: impl FnOnce(&mut [Slot; MAX_ENDPOINTS]) -> R) -> R {
        // SAFETY: `lock` is a valid spin lock (all zero is initialized); the static lives
        // forever; UnsafeCell makes the kernel writing to it through `&self` sound.
        let irql = unsafe { KeAcquireSpinLockRaiseToDpc(self.lock.get()) };
        // SAFETY: we hold the lock.
        let r = f(unsafe { &mut *self.slots.get() });
        // SAFETY: acquired above, at `irql`.
        unsafe { KeReleaseSpinLock(self.lock.get(), irql) };
        r
    }

    pub fn set_root(&self, root: WDFDEVICE) {
        self.root.store(root, Ordering::Release);
    }

    pub fn root(&self) -> WDFDEVICE {
        self.root.load(Ordering::Acquire)
    }

    /// FREE → CREATING: `id` (or the lowest free slot for `ID_ANY`), with what the child
    /// will be. The caller validated kind, fallback and name.
    pub fn reserve(&self, id: u32, kind: u32, fallback: u32, name: &[u16; TEXT]) -> Result<u32, NTSTATUS> {
        self.locked(|slots| {
            let i = if id == ID_ANY {
                slots
                    .iter()
                    .position(|s| s.state == FREE)
                    .ok_or(STATUS_INSUFFICIENT_RESOURCES)?
            } else {
                let i = id as usize;
                match slots.get(i) {
                    None => return Err(STATUS_INVALID_PARAMETER),
                    Some(s) if s.state != FREE => return Err(STATUS_DEVICE_BUSY),
                    Some(_) => i,
                }
            };
            slots[i] = Slot {
                state: control::STATE_CREATING,
                child: null_mut(),
                kind,
                fallback,
                name: *name,
                instance: [0; INSTANCE_TEXT],
            };
            // i < MAX_ENDPOINTS (32): fits.
            Ok(i as u32)
        })
    }

    /// A create that failed before its child existed: back to FREE. (Once the child exists,
    /// its cleanup callback frees the slot.)
    pub fn cancel_reservation(&self, id: u32) {
        self.locked(|slots| {
            if let Some(s) = slots.get_mut(id as usize)
                && s.state == control::STATE_CREATING
                && s.child.is_null()
            {
                *s = Slot::EMPTY;
            }
        });
    }

    /// The reserved slot's child device now exists.
    pub fn set_child(&self, id: u32, child: WDFDEVICE) -> NTSTATUS {
        self.locked(|slots| match slots.get_mut(id as usize) {
            Some(s) if s.state == control::STATE_CREATING && s.child.is_null() => {
                s.child = child;
                STATUS_SUCCESS
            }
            Some(_) => STATUS_DEVICE_BUSY,
            None => STATUS_INVALID_PARAMETER,
        })
    }

    /// The child's circuits are up (its PrepareHardware): READY, with its instance path.
    /// Also after a PnP restart of the child, which keeps it READY.
    pub fn mark_ready(&self, id: u32, child: WDFDEVICE, instance: &[u16; INSTANCE_TEXT]) {
        self.locked(|slots| {
            if let Some(s) = slots.get_mut(id as usize)
                && s.child == child
                && matches!(s.state, control::STATE_CREATING | control::STATE_READY)
            {
                s.state = control::STATE_READY;
                s.instance = *instance;
            }
        });
    }

    /// READY (or CREATING with its child) → REMOVING. Returns the child, referenced (the
    /// caller dereferences it after calling ACX outside the lock), or `Ok(None)` if it's being
    /// removed already.
    pub fn begin_destroy(&self, id: u32) -> Result<Option<WDFDEVICE>, NTSTATUS> {
        self.locked(|slots| {
            let s = slots.get_mut(id as usize).ok_or(STATUS_NOT_FOUND)?;
            match s.state {
                FREE => Err(STATUS_NOT_FOUND),
                control::STATE_REMOVING => Ok(None),
                _ if s.child.is_null() => Err(STATUS_DEVICE_BUSY), // still being created
                _ => {
                    s.state = control::STATE_REMOVING;
                    // SAFETY: the child is alive while set (we hold the lock); the reference
                    // keeps its memory until the caller is done with it.
                    unsafe {
                        call_unsafe_wdf_function_binding!(
                            WdfObjectReferenceActual,
                            s.child.cast(),
                            null_mut(),
                            line!() as i32,
                            c"pool.rs".as_ptr().cast_mut()
                        );
                    }
                    Ok(Some(s.child))
                }
            }
        })
    }

    /// ACX refused to remove it: READY again.
    pub fn abort_destroy(&self, id: u32, child: WDFDEVICE) {
        self.locked(|slots| {
            if let Some(s) = slots.get_mut(id as usize)
                && s.child == child
                && s.state == control::STATE_REMOVING
            {
                s.state = control::STATE_READY;
            }
        });
    }

    /// The child is being deleted (its cleanup callback): the slot is FREE again.
    pub fn unregister(&self, id: u32, child: WDFDEVICE) {
        self.locked(|slots| {
            if let Some(s) = slots.get_mut(id as usize)
                && s.child == child
            {
                *s = Slot::EMPTY;
            }
        });
    }

    /// Change what an endpoint does with no engine attached.
    pub fn set_fallback(&self, id: u32, fallback: u32) -> NTSTATUS {
        self.locked(|slots| {
            let Some(s) = slots.get_mut(id as usize) else {
                return STATUS_NOT_FOUND;
            };
            let Some(child) = s.live_child() else {
                return if s.state == FREE { STATUS_NOT_FOUND } else { STATUS_DEVICE_BUSY };
            };
            if !control::fallback_allowed(s.kind, fallback) {
                return STATUS_INVALID_PARAMETER;
            }
            s.fallback = fallback;
            // SAFETY: the child is alive while set (lock held) and carries an EndpointContext.
            let ep = unsafe { &*wdf_context::get::<EndpointContext, _>(child) };
            ep.fallback.store(fallback, Ordering::Release);
            STATUS_SUCCESS
        })
    }
}

/// Dereference a child `begin_destroy` referenced.
pub fn release_child(child: WDFDEVICE) {
    // SAFETY: referenced once in `begin_destroy` (null tag), dereferenced once here.
    unsafe {
        call_unsafe_wdf_function_binding!(
            WdfObjectDereferenceActual,
            child.cast(),
            null_mut(),
            line!() as i32,
            c"pool.rs".as_ptr().cast_mut()
        );
    }
}
