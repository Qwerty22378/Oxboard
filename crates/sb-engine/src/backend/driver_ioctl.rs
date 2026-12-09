//! The real [`DriverLink`]: the soundboard driver's stream device (`\\.\SoundboardStream`),
//! spoken to through the `sb_ring::ioctl` ABI (milestone D6).
//!
//! Attaching is a **held request**: `IOCTL_SB_ATTACH_BUFFER` goes out overlapped with the
//! ring as its output buffer, so the I/O manager locks the ring's pages, and the driver keeps
//! the request pending for as long as the endpoint is attached. A refusal completes the
//! request before `DeviceIoControl` returns, yet the call can still say `ERROR_IO_PENDING`
//! (WDF pends whatever goes through `EvtIoInCallerContext`), so `attach` looks at the
//! completion right away: pending and not complete means "attached". The request completes when the
//! attachment ends: our [`IoctlDriver::detach`] (DETACH), a cancel, the handle closing, or the
//! endpoint going away (`STATUS_DEVICE_REMOVED`, see [`IoctlDriver::lost`]). Only after that
//! completion may the ring's memory go, so `detach` waits for it.
//!
//! The device's SDDL lets in SYSTEM and Administrators only: run elevated (or from the
//! service, once it exists).

use super::driver::{DriverLink, SharedRing, VirtualInfo, Wake};
use sb_ring::ioctl::{AttachBuffer, Detach, Direction, IOCTL_SB_ATTACH_BUFFER, IOCTL_SB_DETACH, PERIOD_FRAMES};
use std::sync::Arc;
use std::time::Duration;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE, WAIT_OBJECT_0, WIN32_ERROR,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING,
};
use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::core::HSTRING;

/// An owned kernel handle, closed on drop. Stored as an integer so the owner can be `Send`.
struct Owned(isize);

impl Owned {
    fn get(&self) -> HANDLE {
        HANDLE(self.0 as *mut core::ffi::c_void)
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: we own the handle and close it once.
        unsafe {
            let _ = CloseHandle(self.get());
        }
    }
}

fn event(manual_reset: bool) -> Result<Owned, String> {
    // SAFETY: plain event creation; the handle is owned by the returned value.
    let h = unsafe { CreateEventW(None, manual_reset, false, None) }.map_err(|e| format!("CreateEventW: {e}"))?;
    Ok(Owned(h.0 as isize))
}

/// A [`Wake`] backed by an auto-reset Windows event, which the driver signals after each pass.
pub struct EventWake(Owned);

impl EventWake {
    pub fn new() -> Result<Self, String> {
        Ok(Self(event(false)?))
    }
}

impl Wake for EventWake {
    fn wait(&self, timeout: Duration) -> bool {
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: the handle is a live event we own.
        unsafe { WaitForSingleObject(self.0.get(), ms) == WAIT_OBJECT_0 }
    }

    fn signal(&self) {
        // SAFETY: as above.
        unsafe {
            let _ = SetEvent(self.0.get());
        }
    }

    fn raw_event(&self) -> Option<isize> {
        Some(self.0.0)
    }
}

/// One attached half: the pending ATTACH_BUFFER request and what must outlive it.
struct Attachment {
    endpoint: u32,
    direction: Direction,
    /// The pending request's OVERLAPPED: boxed, so its address stays put while pending.
    overlapped: Box<OVERLAPPED>,
    /// Signalled when the request completes (the OVERLAPPED's own event: several requests
    /// are pending on one handle, so the handle itself can't be waited on).
    _done: Owned,
    /// The driver has these pages locked until the request completes.
    ring: Arc<SharedRing>,
    /// The driver holds a reference to this event while attached.
    _wake: Arc<dyn Wake>,
}

// The OVERLAPPED's raw pointers are only touched through the owning link.
unsafe impl Send for Attachment {}

/// The soundboard driver's data plane.
pub struct IoctlDriver {
    device: Owned,
    attached: Vec<Attachment>,
}

impl IoctlDriver {
    /// Open `\\.\SoundboardStream`. Fails with access denied if another process has it
    /// (it's exclusive) or this one isn't elevated (the SDDL).
    pub fn open() -> Result<Self, String> {
        let path = HSTRING::from(sb_ring::ioctl::STREAM_PATH);
        // SAFETY: plain open; the handle is owned below.
        let h = unsafe {
            CreateFileW(
                &path,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(FILE_FLAG_OVERLAPPED.0),
                None,
            )
        }
        .map_err(|e| format!("open {}: {e}", sb_ring::ioctl::STREAM_PATH))?;
        Ok(Self {
            device: Owned(h.0 as isize),
            attached: Vec::new(),
        })
    }

    /// Attachments the driver ended on its own (the endpoint went away), with the reason;
    /// they're forgotten here, so the caller should treat each as a lost device.
    pub fn lost(&mut self) -> Vec<(u32, Direction, String)> {
        let mut lost = Vec::new();
        let mut i = 0;
        while i < self.attached.len() {
            // HasOverlappedIoCompleted: Internal holds the NTSTATUS, STATUS_PENDING (0x103) while pending.
            if self.attached[i].overlapped.Internal != 0x103 {
                let a = self.attached.remove(i);
                let why = match self.finish(&a) {
                    Ok(()) => "the driver ended the attachment".to_string(),
                    Err(e) => e,
                };
                lost.push((a.endpoint, a.direction, why));
            } else {
                i += 1;
            }
        }
        lost
    }

    /// Wait for `a`'s request to complete and return how it ended.
    fn finish(&self, a: &Attachment) -> Result<(), String> {
        let mut n = 0u32;
        // SAFETY: the OVERLAPPED belongs to a request issued on this handle; waiting is
        // what makes freeing it (and the ring) safe.
        unsafe { GetOverlappedResult(self.device.get(), &*a.overlapped, &mut n, true) }
            .map_err(|e| format!("{e}"))
    }

    /// One synchronous IOCTL on the overlapped handle (issue, then wait).
    fn ioctl(&self, code: u32, input: &[u8]) -> Result<(), String> {
        let done = event(true)?;
        let mut ov = OVERLAPPED {
            hEvent: done.get(),
            ..Default::default()
        };
        // SAFETY: `input` and `ov` outlive the call and the wait below.
        let r = unsafe {
            DeviceIoControl(
                self.device.get(),
                code,
                Some(input.as_ptr().cast()),
                input.len() as u32,
                None,
                0,
                None,
                Some(&mut ov),
            )
        };
        match r {
            Ok(()) => Ok(()),
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                let mut n = 0u32;
                // SAFETY: as above.
                unsafe { GetOverlappedResult(self.device.get(), &ov, &mut n, true) }.map_err(|e| format!("{e}"))
            }
            Err(e) => Err(format!("{e}")),
        }
    }
}

fn bytes_of<T: Copy>(v: &T) -> &[u8] {
    // SAFETY: `T` is a plain `#[repr(C)]` ABI struct (Copy, no padding surprises read as data).
    unsafe { std::slice::from_raw_parts((v as *const T).cast::<u8>(), size_of::<T>()) }
}

impl DriverLink for IoctlDriver {
    fn new_wake(&self) -> Result<Arc<dyn Wake>, String> {
        Ok(Arc::new(EventWake::new()?))
    }

    fn attach(
        &mut self,
        endpoint: u32,
        direction: Direction,
        ring: Arc<SharedRing>,
        wake: Arc<dyn Wake>,
    ) -> Result<VirtualInfo, String> {
        let event_handle = wake
            .raw_event()
            .ok_or("the driver needs an event wake (IoctlDriver::new_wake)")?;
        let req = AttachBuffer {
            endpoint_id: endpoint,
            direction: direction as u32,
            event: event_handle as u64,
        };
        let (ptr, len) = ring.raw();
        let done = event(true)?;
        let mut overlapped = Box::new(OVERLAPPED {
            hEvent: done.get(),
            ..Default::default()
        });
        let input = bytes_of(&req);
        // SAFETY: `input` lives for the call (the driver copies it synchronously); the ring
        // and the OVERLAPPED live in `Attachment` until the request completes.
        let r = unsafe {
            DeviceIoControl(
                self.device.get(),
                IOCTL_SB_ATTACH_BUFFER,
                Some(input.as_ptr().cast()),
                input.len() as u32,
                Some(ptr.cast()),
                len as u32,
                None,
                Some(&mut *overlapped),
            )
        };
        match r {
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                // A refusal is already complete here, even though the call said pending
                // (see the module docs): check before calling it attached.
                // SAFETY: `done` is the request's live completion event.
                if unsafe { WaitForSingleObject(done.get(), 0) } == WAIT_OBJECT_0 {
                    let mut n = 0u32;
                    // SAFETY: the request completed; this just reads its result.
                    return match unsafe { GetOverlappedResult(self.device.get(), &*overlapped, &mut n, false) } {
                        Ok(()) => Err(format!("endpoint {endpoint} ({direction:?}): the driver ended the attach at once")),
                        Err(e) => Err(format!("endpoint {endpoint} ({direction:?}): {}", describe(e))),
                    };
                }
                self.attached.push(Attachment {
                    endpoint,
                    direction,
                    overlapped,
                    _done: done,
                    ring,
                    _wake: wake,
                });
                Ok(VirtualInfo {
                    period_frames: PERIOD_FRAMES as usize,
                })
            }
            // Completed at once: the driver refused it (or detached it already).
            Ok(()) => Err(format!("endpoint {endpoint} ({direction:?}): the driver completed the attach at once")),
            Err(e) => Err(format!("endpoint {endpoint} ({direction:?}): {}", describe(e))),
        }
    }

    fn detach(&mut self, endpoint: u32, direction: Direction) {
        let Some(i) = self
            .attached
            .iter()
            .position(|a| a.endpoint == endpoint && a.direction == direction)
        else {
            return;
        };
        let a = self.attached.remove(i);
        let req = Detach {
            endpoint_id: endpoint,
            direction: direction as u32,
        };
        if self.ioctl(IOCTL_SB_DETACH, bytes_of(&req)).is_err() {
            // Already detached by the driver, or DETACH refused: cancel ours directly.
            // SAFETY: the OVERLAPPED is that of a request on this handle.
            unsafe {
                let _ = CancelIoEx(self.device.get(), Some(&*a.overlapped));
            }
        }
        // The driver unlocks the pages when it completes the request: wait for that before
        // the ring (and the OVERLAPPED) can go.
        let _ = self.finish(&a);
        drop(a.ring);
    }
}

impl Drop for IoctlDriver {
    fn drop(&mut self) {
        let all: Vec<(u32, Direction)> = self.attached.iter().map(|a| (a.endpoint, a.direction)).collect();
        for (e, d) in all {
            self.detach(e, d);
        }
    }
}


/// The driver's refusals, in words (NTSTATUS → Win32 error as the I/O manager maps them).
fn describe(e: windows::core::Error) -> String {
    let code = WIN32_ERROR::from_error(&e).map(|w| w.0);
    let why = match code {
        Some(1168) => "no such endpoint (ERROR_NOT_FOUND)",
        Some(170) => "already attached (ERROR_BUSY)",
        Some(87) => "refused: bad request, ring or direction (ERROR_INVALID_PARAMETER)",
        Some(6) => "bad event handle (ERROR_INVALID_HANDLE)",
        Some(5) => "access denied (not elevated, or the device is held by another process)",
        _ => "",
    };
    if why.is_empty() { format!("{e}") } else { format!("{why}: {e}") }
}
