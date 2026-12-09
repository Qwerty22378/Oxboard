//! Owned UTF-16 strings that can be handed to WDF as `PCUNICODE_STRING`.

use alloc::vec::Vec;

use wdk_sys::UNICODE_STRING;

/// A UTF-16 copy of a Rust string. WDF copies every string it is given,
/// so these only need to live until the call returns.
pub struct OwnedUnicode(Vec<u16>);

impl OwnedUnicode {
    /// `None` if the string is too long for a UNICODE_STRING (> 32767 chars).
    #[must_use]
    pub fn new(s: &str) -> Option<Self> {
        let v: Vec<u16> = s.encode_utf16().collect();
        (v.len() * 2 <= usize::from(u16::MAX)).then_some(Self(v))
    }

    /// A UNICODE_STRING view. It points into `self`, so keep `self` alive
    /// (and unmoved) for as long as the view is used.
    #[must_use]
    pub fn as_unicode(&self) -> UNICODE_STRING {
        // Fits: checked in `new`.
        #[allow(clippy::cast_possible_truncation)]
        let bytes = (self.0.len() * 2) as u16;
        UNICODE_STRING {
            Length: bytes,
            MaximumLength: bytes,
            // WDF takes these as PCUNICODE_STRING and never writes through them.
            Buffer: self.0.as_ptr().cast_mut(),
        }
    }
}
