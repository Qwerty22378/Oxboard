//! The cable's loopback ring: what plays into a cable's speaker comes out of its mic.
//!
//! Pure Rust with no kernel calls, so it's tested with plain `rustc --test`, like
//! clock.rs. The kernel side (a spin lock around it, owned by the cable child) is
//! `endpoint::LoopbackRing`.
//!
//! - `write` and `read` are monotonic byte counters; the buffer index is `pos % RING_BYTES`.
//! - The writer (the render timer) never blocks: it overwrites. If it laps the
//!   reader, the reader notices and skips ahead.
//! - The reader (the capture timer) keeps latency bounded: when more than
//!   `max_latency` bytes are waiting, it skips to the newest `max_latency`.
//! - Nothing to read is an underrun: the reader gets silence and doesn't advance.
//!
//! Every length must be a multiple of the format's block align (packet sizes are),
//! so skipping never splits a frame and swaps channels.

/// 64 KiB: ~340 ms of 48 kHz 16-bit stereo, ~170 ms of float. Far more than the
/// ~20 ms the reader keeps, so a late reader never sees half-overwritten data.
/// A power of two, so a lapped reader (which skips to `write - RING_BYTES`) stays
/// on a frame boundary for every block align we use (4 and 8).
pub const RING_BYTES: usize = 64 * 1024;

/// All zero is a valid, empty ring (it lives in zero-filled pool memory).
pub struct Ring {
    write: u64,
    read: u64,
    buf: [u8; RING_BYTES],
}

impl Ring {
    /// Bytes written but not yet read.
    #[must_use]
    pub fn available(&self) -> u64 {
        self.write - self.read
    }

    /// Copy `len` bytes from `src` into the ring. Lengths over `RING_BYTES` keep only
    /// their last `RING_BYTES` bytes (the rest would be overwritten anyway).
    ///
    /// # Safety
    /// `src` must be valid for reading `len` bytes.
    pub unsafe fn write(&mut self, src: *const u8, len: usize) {
        let (src, len) = if len > RING_BYTES {
            // SAFETY: `len - RING_BYTES < len`, inside `src`.
            (unsafe { src.add(len - RING_BYTES) }, RING_BYTES)
        } else {
            (src, len)
        };
        let at = self.index(self.write);
        let first = len.min(RING_BYTES - at);
        // SAFETY: `src` is readable for `len` bytes (caller); the ring spans are in
        // bounds (`at + first <= RING_BYTES`, `len - first <= at`); `src` isn't in
        // the ring, so they don't overlap.
        unsafe {
            core::ptr::copy_nonoverlapping(src, self.buf.as_mut_ptr().add(at), first);
        }
        // SAFETY: as above, the wrapped part goes to the start of the buffer.
        unsafe {
            core::ptr::copy_nonoverlapping(src.add(first), self.buf.as_mut_ptr(), len - first);
        }
        self.write += len as u64;
    }

    /// Copy `len` bytes out of the ring into `dst`, keeping at most `max_latency`
    /// bytes queued. Returns false on an underrun: `dst` is then silence (zeros) and
    /// nothing is consumed.
    ///
    /// # Safety
    /// `dst` must be valid for writing `len` bytes.
    pub unsafe fn read(&mut self, dst: *mut u8, len: usize, max_latency: u64) -> bool {
        let len64 = len as u64;
        // Lapped, or too far behind: skip to the newest `max_latency` bytes. Never
        // less than one read's worth, or a steady writer could never be read.
        let keep = max_latency.max(len64).min(RING_BYTES as u64);
        if self.available() > keep {
            self.read = self.write - keep;
        }

        if len > RING_BYTES || self.available() < len64 {
            // SAFETY: `dst` is writable for `len` bytes (caller).
            unsafe { core::ptr::write_bytes(dst, 0, len) };
            return false;
        }

        let at = self.index(self.read);
        let first = len.min(RING_BYTES - at);
        // SAFETY: `dst` is writable for `len` bytes (caller); the ring spans are in
        // bounds as in `write`; `dst` isn't in the ring.
        unsafe {
            core::ptr::copy_nonoverlapping(self.buf.as_ptr().add(at), dst, first);
        }
        // SAFETY: as above, the wrapped part comes from the start of the buffer.
        unsafe {
            core::ptr::copy_nonoverlapping(self.buf.as_ptr(), dst.add(first), len - first);
        }
        self.read += len64;
        true
    }

    /// Forget everything queued (e.g. when the reader starts, so it doesn't play
    /// stale audio).
    pub fn drain(&mut self) {
        self.read = self.write;
    }

    fn index(&self, pos: u64) -> usize {
        // RING_BYTES fits in usize, so the remainder does too.
        (pos % RING_BYTES as u64) as usize
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{boxed::Box, vec, vec::Vec};

    const PKT: usize = 1920;

    fn ring() -> Box<Ring> {
        // Like the pool memory it lives in: zero-filled.
        // SAFETY: all-zero is a valid Ring (two integers and a byte array).
        unsafe { Box::new(core::mem::zeroed()) }
    }

    fn packet(seed: u8) -> Vec<u8> {
        (0..PKT).map(|i| seed.wrapping_add(i as u8)).collect()
    }

    fn write(r: &mut Ring, data: &[u8]) {
        // SAFETY: `data` is a live slice of its length.
        unsafe { r.write(data.as_ptr(), data.len()) };
    }

    fn read(r: &mut Ring, len: usize, max: u64) -> (bool, Vec<u8>) {
        let mut out = vec![0xAA; len];
        // SAFETY: `out` is a live buffer of `len` bytes.
        let ok = unsafe { r.read(out.as_mut_ptr(), len, max) };
        (ok, out)
    }

    #[test]
    fn empty_ring_underruns_with_silence() {
        let mut r = ring();
        let (ok, out) = read(&mut r, PKT, 2 * PKT as u64);
        assert!(!ok);
        assert!(out.iter().all(|&b| b == 0));
        assert_eq!(r.available(), 0);
    }

    #[test]
    fn what_goes_in_comes_out() {
        let mut r = ring();
        for n in 0..100u8 {
            write(&mut r, &packet(n));
            let (ok, out) = read(&mut r, PKT, 2 * PKT as u64);
            assert!(ok);
            assert_eq!(out, packet(n));
        }
    }

    #[test]
    fn wraps_around_the_end() {
        let mut r = ring();
        // Odd size, so writes straddle the end of the buffer at different points.
        let len = 1764;
        for n in 0..200u32 {
            let data: Vec<u8> = (0..len).map(|i| (i as u32 ^ n) as u8).collect();
            write(&mut r, &data);
            let (ok, out) = read(&mut r, len, len as u64);
            assert!(ok);
            assert_eq!(out, data, "pass {n}");
        }
    }

    #[test]
    fn latency_is_bounded() {
        let mut r = ring();
        for n in 0..10u8 {
            write(&mut r, &packet(n));
        }
        // 10 packets queued, keep 2: the reader skips to packet 8.
        let (ok, out) = read(&mut r, PKT, 2 * PKT as u64);
        assert!(ok);
        assert_eq!(out, packet(8));
        assert_eq!(r.available(), PKT as u64);
    }

    #[test]
    fn lapped_reader_skips_ahead() {
        let mut r = ring();
        // Far more than the ring holds: the oldest data is gone.
        for n in 0..100u8 {
            write(&mut r, &packet(n));
        }
        let (ok, out) = read(&mut r, PKT, u64::MAX);
        assert!(ok);
        // It reads the oldest byte still in the ring: stream position write - RING_BYTES.
        let start = 100 * PKT - RING_BYTES;
        let expected: Vec<u8> = (start..start + PKT)
            .map(|p| ((p / PKT) as u8).wrapping_add((p % PKT) as u8))
            .collect();
        assert_eq!(out, expected);
        assert_eq!(r.available(), (RING_BYTES - PKT) as u64);
    }

    #[test]
    fn underrun_consumes_nothing() {
        let mut r = ring();
        write(&mut r, &packet(1)[..PKT / 2]);
        let (ok, _) = read(&mut r, PKT, 2 * PKT as u64);
        assert!(!ok);
        assert_eq!(r.available(), (PKT / 2) as u64);
        write(&mut r, &packet(1)[PKT / 2..]);
        let (ok, out) = read(&mut r, PKT, 2 * PKT as u64);
        assert!(ok);
        assert_eq!(out, packet(1));
    }

    #[test]
    fn drain_forgets_the_backlog() {
        let mut r = ring();
        write(&mut r, &packet(1));
        r.drain();
        assert!(!read(&mut r, PKT, 2 * PKT as u64).0);
        write(&mut r, &packet(2));
        assert_eq!(read(&mut r, PKT, 2 * PKT as u64).1, packet(2));
    }

    #[test]
    fn oversized_write_keeps_the_tail() {
        let mut r = ring();
        let big: Vec<u8> = (0..RING_BYTES + 100).map(|i| (i % 251) as u8).collect();
        write(&mut r, &big);
        assert_eq!(r.available(), RING_BYTES as u64);
        let (ok, out) = read(&mut r, PKT, u64::MAX);
        assert!(ok);
        assert_eq!(out[..], big[100..100 + PKT]);
    }
}
