//! Control-plane IOCTL ABI between the controller and the driver (the control device,
//! [`CONTROL_PATH`]): creating and destroying the driver's endpoints at runtime (milestone D7).
//!
//! Nothing exists at boot. The controller **creates** an endpoint when an app gets routed and
//! **destroys** it when the route goes; each one is a child device of the driver's root, of
//! one of three kinds (a speaker, a mic, or a cable with both). Fixed-size `repr(C)` records,
//! strings as NUL-terminated UTF-16 in fixed arrays. The driver validates every field (see the
//! crate docs); [`valid_kind`], [`fallback_allowed`] and [`valid_name`] are the rules, shared so
//! the driver and the controller's fake can't disagree.
//!
//! **IDs are slots** (`0..MAX_ENDPOINTS`), and a slot is the child's device instance ID. The
//! same slot gives the same Windows endpoint ID, so Windows' per-app routes and settings
//! survive a re-create (driver notes, spike 3): the controller asks for the slot it persisted,
//! or [`ID_ANY`]. The engine attaches to an endpoint by the same ID; a cable's two halves are
//! that ID plus a direction (`sb_ring::ioctl::Direction`).
//!
//! Lifecycle of a slot: free → `CREATE_ENDPOINT` → [`STATE_CREATING`] (the child exists; its
//! circuits are being built) → [`STATE_READY`] (Windows builds its audio endpoint a moment
//! later) → `DESTROY_ENDPOINT` → [`STATE_REMOVING`] (streams and attachments being torn down;
//! creating this slot again fails until it's done) → free (gone from the list).
//!
//! ABI 1 (a fixed pool enabled and disabled with `SET_ENDPOINT`, reporting Windows endpoint
//! IDs the driver can't know) is retired.

use crate::ioctl::sb;

/// The control device's name. The driver creates it as a WDF control device next to the ACX
/// device (ACX owns the audio device's request dispatch), so it has no device interface: user
/// mode opens it by path. Only the controller opens it, and only one handle at a time.
pub const CONTROL_DEVICE: &str = "SoundboardControl";
/// The kernel object name (`WdfDeviceInitAssignName`).
pub const CONTROL_NT_NAME: &str = r"\Device\SoundboardControl";
/// The symbolic link the driver creates (`WdfDeviceCreateSymbolicLink`).
pub const CONTROL_LINK: &str = r"\DosDevices\SoundboardControl";
/// What user mode passes to `CreateFileW`.
pub const CONTROL_PATH: &str = r"\\.\SoundboardControl";

/// Bumped on any incompatible change; `DriverInfo::abi_version` must match.
pub const CONTROL_ABI: u32 = 2;
/// Slots: endpoint IDs are `0..MAX_ENDPOINTS`.
pub const MAX_ENDPOINTS: usize = 32;
/// UTF-16 units in a name, NUL included.
pub const TEXT: usize = 64;
/// UTF-16 units in a device instance path, NUL included (Windows' `MAX_DEVICE_ID_LEN`).
pub const INSTANCE_TEXT: usize = 200;
/// `CreateEndpoint::id`: any free slot (the lowest).
pub const ID_ANY: u32 = u32::MAX;

/// Output: [`DriverInfo`]. Also the controller's heartbeat: it fails once the driver is going.
pub const IOCTL_SB_GET_INFO: u32 = sb(0x01);
/// Output: one [`EndpointInfo`] per existing endpoint, by ID (as many as fit the buffer).
pub const IOCTL_SB_LIST_ENDPOINTS: u32 = sb(0x02);
// 0x03 was SET_ENDPOINT (ABI 1): retired, don't reuse.
/// Input: [`SetFallback`].
pub const IOCTL_SB_SET_FALLBACK: u32 = sb(0x04);
/// Input: [`CreateEndpoint`]; output: [`EndpointId`] (the slot it got). Returns once the child
/// exists; Windows' audio endpoint appears a moment later.
pub const IOCTL_SB_CREATE_ENDPOINT: u32 = sb(0x05);
/// Input: [`EndpointId`]. Returns at once; the endpoint is [`STATE_REMOVING`] until its streams
/// and the engine's attachments (completed with `STATUS_DEVICE_REMOVED`) are gone.
pub const IOCTL_SB_DESTROY_ENDPOINT: u32 = sb(0x06);

/// One render circuit: apps play into it (`Speakers (<name>)`).
pub const KIND_SPEAKER: u32 = 1;
/// One capture circuit: apps record from it (`Microphone (<name>)`).
pub const KIND_MIC: u32 = 2;
/// Both, on one device, with a loopback between them when no engine is attached.
pub const KIND_CABLE: u32 = 3;

/// The child exists; its circuits are being built.
pub const STATE_CREATING: u32 = 1;
/// Circuits up: Windows builds (or has built) the audio endpoint(s).
pub const STATE_READY: u32 = 2;
/// Being destroyed: the slot can't be created again until it leaves the list.
pub const STATE_REMOVING: u32 = 3;

/// With no engine attached, render audio is dropped and capture records silence.
pub const FALLBACK_SILENCE: u32 = 0;
/// Cables only: with no engine attached, what plays into the cable comes out of its mic.
pub const FALLBACK_LOOPBACK: u32 = 1;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverInfo {
    /// [`CONTROL_ABI`].
    pub abi_version: u32,
    pub driver_version: u32,
    /// Slots ([`MAX_ENDPOINTS`] or fewer).
    pub max_endpoints: u32,
    pub _reserved: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateEndpoint {
    /// The slot to create, or [`ID_ANY`].
    pub id: u32,
    /// `KIND_*`.
    pub kind: u32,
    /// `FALLBACK_*` (see [`fallback_allowed`]).
    pub fallback: u32,
    pub _reserved: u32,
    /// What Windows shows (`Speakers (<name>)`); see [`valid_name`].
    pub name: [u16; TEXT],
}

/// One endpoint by ID: `CREATE_ENDPOINT`'s output, `DESTROY_ENDPOINT`'s input.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointId {
    pub id: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointInfo {
    pub id: u32,
    /// `KIND_*`.
    pub kind: u32,
    /// `STATE_*`.
    pub state: u32,
    /// `FALLBACK_*`.
    pub fallback: u32,
    pub name: [u16; TEXT],
    /// The child's device instance path (e.g. `SOUNDBOARD\SPEAKER\1&1272F71A&0&0`). The
    /// driver can't know Windows' endpoint ID; the controller matches the new audio endpoint
    /// to this through the endpoint's `{b3f8fa53-0004-438e-9003-51a46e139bfc},2` property,
    /// which reads `{1}.<instance path>` (spike 3).
    pub instance_id: [u16; INSTANCE_TEXT],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetFallback {
    pub id: u32,
    /// `FALLBACK_*` (see [`fallback_allowed`]).
    pub fallback: u32,
}

const _: () = assert!(core::mem::size_of::<DriverInfo>() == 16);
const _: () = assert!(core::mem::size_of::<CreateEndpoint>() == 16 + 2 * TEXT);
const _: () = assert!(core::mem::size_of::<EndpointId>() == 4);
const _: () = assert!(core::mem::size_of::<EndpointInfo>() == 16 + 2 * TEXT + 2 * INSTANCE_TEXT);
const _: () = assert!(core::mem::size_of::<SetFallback>() == 8);

/// A known `KIND_*`.
pub const fn valid_kind(kind: u32) -> bool {
    matches!(kind, KIND_SPEAKER | KIND_MIC | KIND_CABLE)
}

/// Whether an endpoint of `kind` can have `fallback`: silence for any kind, loopback for
/// cables only (a speaker or mic alone has nothing to loop to).
pub const fn fallback_allowed(kind: u32, fallback: u32) -> bool {
    valid_kind(kind)
        && match fallback {
            FALLBACK_SILENCE => true,
            FALLBACK_LOOPBACK => kind == KIND_CABLE,
            _ => false,
        }
}

/// A name the driver accepts: NUL-terminated within the array, not empty, and no control
/// characters (it becomes a device's friendly name).
pub fn valid_name<const N: usize>(name: &[u16; N]) -> bool {
    let Some(end) = name.iter().position(|u| *u == 0) else {
        return false; // no terminator: never trust the array's end
    };
    end > 0 && name[..end].iter().all(|&u| u >= 0x20 && u != 0x7f)
}

/// Write `s` as NUL-terminated UTF-16. `false` (and an empty string) if it doesn't fit.
pub fn set_text<const N: usize>(dst: &mut [u16; N], s: &str) -> bool {
    *dst = [0; N];
    for (n, unit) in s.encode_utf16().enumerate() {
        if n == N - 1 {
            *dst = [0; N];
            return false;
        }
        dst[n] = unit;
    }
    true
}

/// The units before the first NUL (all of them if there's none: never trust the terminator).
pub fn text<const N: usize>(src: &[u16; N]) -> &[u16] {
    let end = src.iter().position(|u| *u == 0).unwrap_or(N);
    &src[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::String;

    #[test]
    fn codes_are_distinct_from_each_other_and_the_data_plane() {
        let codes = [
            IOCTL_SB_GET_INFO,
            IOCTL_SB_LIST_ENDPOINTS,
            IOCTL_SB_SET_FALLBACK,
            IOCTL_SB_CREATE_ENDPOINT,
            IOCTL_SB_DESTROY_ENDPOINT,
            crate::ioctl::IOCTL_SB_ATTACH_BUFFER,
            crate::ioctl::IOCTL_SB_DETACH,
        ];
        for (i, a) in codes.iter().enumerate() {
            assert!(codes[i + 1..].iter().all(|b| a != b));
        }
        // CTL_CODE(FILE_DEVICE_SOUND, 0x801, METHOD_BUFFERED, FILE_READ_DATA|FILE_WRITE_DATA)
        assert_eq!(IOCTL_SB_GET_INFO, 0x001D_E004);
        // ... 0x805 and 0x806
        assert_eq!(IOCTL_SB_CREATE_ENDPOINT, 0x001D_E014);
        assert_eq!(IOCTL_SB_DESTROY_ENDPOINT, 0x001D_E018);
    }

    #[test]
    fn control_paths_name_the_same_device() {
        crate::ioctl::tests::assert_paths(CONTROL_DEVICE, CONTROL_NT_NAME, CONTROL_LINK, CONTROL_PATH);
    }

    #[test]
    fn ids_are_slots_and_any_is_outside_them() {
        assert!(ID_ANY as usize >= MAX_ENDPOINTS);
    }

    #[test]
    fn kinds_and_fallbacks() {
        assert!(!valid_kind(0), "zero (an all-zero request) is no kind");
        assert!(valid_kind(KIND_SPEAKER) && valid_kind(KIND_MIC) && valid_kind(KIND_CABLE));
        assert!(!valid_kind(4));
        for kind in [KIND_SPEAKER, KIND_MIC, KIND_CABLE] {
            assert!(fallback_allowed(kind, FALLBACK_SILENCE));
            assert!(!fallback_allowed(kind, 2));
        }
        assert!(fallback_allowed(KIND_CABLE, FALLBACK_LOOPBACK));
        assert!(!fallback_allowed(KIND_SPEAKER, FALLBACK_LOOPBACK));
        assert!(!fallback_allowed(KIND_MIC, FALLBACK_LOOPBACK));
        assert!(!fallback_allowed(9, FALLBACK_SILENCE));
    }

    #[test]
    fn names_must_be_terminated_non_empty_and_printable() {
        let mut n = [0u16; TEXT];
        assert!(!valid_name(&n), "empty");
        assert!(set_text(&mut n, "Discord"));
        assert!(valid_name(&n));
        assert!(set_text(&mut n, "Música ♪"));
        assert!(valid_name(&n), "any printable UTF-16");
        assert!(set_text(&mut n, "tab\there"));
        assert!(!valid_name(&n), "control character");
        assert!(!valid_name(&[b'x' as u16; TEXT]), "no terminator");
    }

    #[test]
    fn text_round_trips_and_never_trusts_the_terminator() {
        let mut t = [0u16; TEXT];
        assert!(set_text(&mut t, "Discord"));
        assert_eq!(String::from_utf16(text(&t)).unwrap(), "Discord");
        let long = "x".repeat(TEXT);
        assert!(!set_text(&mut t, &long));
        assert!(text(&t).is_empty());
        let unterminated = [b'a' as u16; TEXT];
        assert_eq!(text(&unterminated).len(), TEXT);
        let mut inst = [0u16; INSTANCE_TEXT];
        assert!(set_text(&mut inst, r"SOUNDBOARD\SPEAKER\1&1272F71A&0&0"));
        assert_eq!(text(&inst).len(), 33);
    }
}
