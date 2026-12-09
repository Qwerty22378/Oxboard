//! Data-plane IOCTL ABI between the engine and the driver (the stream device, [`STREAM_PATH`]). Both sides use
//! these definitions; the driver must still treat every request as hostile (see the crate
//! docs).
//!
//! **Attaching is a held request** (driver notes, "Shared memory"): the engine sends
//! [`IOCTL_SB_ATTACH_BUFFER`] (`METHOD_OUT_DIRECT`) with the ring as the *output* buffer, on a
//! handle opened with `FILE_FLAG_OVERLAPPED`. The I/O manager locks the pages; the driver
//! validates everything synchronously and then **keeps the request pending** for as long as
//! the endpoint is attached:
//! - a refusal completes the request before `DeviceIoControl` returns, but the call may still
//!   say `ERROR_IO_PENDING` (WDF pends every request it passes through `EvtIoInCallerContext`):
//!   so check the request's completion right away; *pending and not complete* means attached;
//! - the request completes when the attachment ends: [`IOCTL_SB_DETACH`] (success),
//!   `CancelIoEx` or the handle closing (cancelled), or the endpoint going away
//!   (`STATUS_DEVICE_REMOVED`). Only then may the engine free the ring.

/// The stream device's name: a WDF control device, like [`crate::control::CONTROL_DEVICE`].
/// Only the engine host opens it, and only one handle at a time. It hands kernel-locked memory
/// and kernel-signaled events to whoever holds it, so the driver's SDDL must stay tight.
pub const STREAM_DEVICE: &str = "SoundboardStream";
/// The kernel object name (`WdfDeviceInitAssignName`).
pub const STREAM_NT_NAME: &str = r"\Device\SoundboardStream";
/// The symbolic link the driver creates (`WdfDeviceCreateSymbolicLink`).
pub const STREAM_LINK: &str = r"\DosDevices\SoundboardStream";
/// What user mode passes to `CreateFileW`.
pub const STREAM_PATH: &str = r"\\.\SoundboardStream";

/// `FILE_DEVICE_SOUND`.
const DEVICE_SOUND: u32 = 0x0000_001D;
const METHOD_BUFFERED: u32 = 0;
const METHOD_OUT_DIRECT: u32 = 2;
const FILE_READ_WRITE: u32 = 0x0003; // FILE_READ_DATA | FILE_WRITE_DATA

/// Windows' `CTL_CODE` macro.
pub const fn ctl_code(device: u32, function: u32, method: u32, access: u32) -> u32 {
    (device << 16) | (access << 14) | (function << 2) | method
}

/// Custom function codes start at 0x800.
pub(crate) const fn sb(function: u32) -> u32 {
    ctl_code(DEVICE_SOUND, 0x800 + function, METHOD_BUFFERED, FILE_READ_WRITE)
}

/// Attach a ring and an event to one half of an endpoint. Input: [`AttachBuffer`]; output
/// buffer: the ring itself (header first). Held pending while attached (see the module docs).
pub const IOCTL_SB_ATTACH_BUFFER: u32 = ctl_code(DEVICE_SOUND, 0x800 + 0x10, METHOD_OUT_DIRECT, FILE_READ_WRITE);
// 0x11 was SET_EVENT: the event now travels in `AttachBuffer`. Don't reuse the code.
/// End an attachment: the held ATTACH_BUFFER request completes, then this one. Input: [`Detach`].
pub const IOCTL_SB_DETACH: u32 = sb(0x12);

/// Frames the driver moves per timer pass: 10 ms at 48 kHz. Nominal: the real size is the
/// packet size audiodg asks for, which is this in shared mode. The attach request stays
/// pending, so it can't report it; the engine sizes its rings from this.
pub const PERIOD_FRAMES: u32 = 480;

/// Which way audio flows through an endpoint, from the engine's point of view.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Apps render into the endpoint; the driver produces into the ring, the engine consumes.
    FromApps = 1,
    /// The engine produces into the ring; the driver feeds the endpoint's capture side.
    ToApps = 2,
}

/// [`IOCTL_SB_ATTACH_BUFFER`]'s input. The ring is the request's output buffer: its length
/// must equal `ring_bytes(capacity)` from the header, and it must be 64-byte aligned
/// (page-aligned in practice).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachBuffer {
    pub endpoint_id: u32,
    /// [`Direction`] as u32 (validated by the driver; never trust an enum from user mode).
    /// A cable is one endpoint with both halves; a speaker only has `FromApps`, a mic `ToApps`.
    pub direction: u32,
    /// An auto-reset event `HANDLE` (widened to 64 bits) the driver signals after each pass.
    /// The driver references it with the caller's access rights, so it must allow
    /// `EVENT_MODIFY_STATE`.
    pub event: u64,
}

/// [`IOCTL_SB_DETACH`]'s input: which half of which endpoint.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detach {
    pub endpoint_id: u32,
    /// [`Direction`] as u32.
    pub direction: u32,
}

const _: () = assert!(core::mem::size_of::<AttachBuffer>() == 16);
const _: () = assert!(core::mem::size_of::<Detach>() == 8);

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The three spellings of one device agree with its name.
    pub(crate) fn assert_paths(name: &str, nt: &str, link: &str, path: &str) {
        assert_eq!(nt.strip_prefix(r"\Device\"), Some(name));
        assert_eq!(link.strip_prefix(r"\DosDevices\"), Some(name));
        assert_eq!(path.strip_prefix(r"\\.\"), Some(name));
    }

    #[test]
    fn stream_paths_name_the_same_device() {
        assert_paths(STREAM_DEVICE, STREAM_NT_NAME, STREAM_LINK, STREAM_PATH);
        assert_ne!(STREAM_DEVICE, crate::control::CONTROL_DEVICE);
    }

    #[test]
    fn ctl_code_matches_the_windows_macro() {
        // CTL_CODE(FILE_DEVICE_SOUND, 0x810, METHOD_OUT_DIRECT, FILE_READ_DATA|FILE_WRITE_DATA)
        assert_eq!(IOCTL_SB_ATTACH_BUFFER, 0x001D_E042);
        // CTL_CODE(FILE_DEVICE_SOUND, 0x812, METHOD_BUFFERED, FILE_READ_DATA|FILE_WRITE_DATA)
        assert_eq!(IOCTL_SB_DETACH, 0x001D_E048);
        assert_eq!(IOCTL_SB_ATTACH_BUFFER & 3, METHOD_OUT_DIRECT);
    }
}
