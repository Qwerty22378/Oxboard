//! Conversion between the endpoints' device format (16-bit PCM stereo, see
//! `ks::endpoint_format`) and the engine's ring frames (f32 stereo, `sb_ring::Frame`).
//!
//! Pure Rust, tested with plain `rustc --test` like clock.rs and loopback.rs. Runs in the
//! timer pass at DISPATCH_LEVEL: on x64 kernel code may use SSE there (the trap frame saves
//! the volatile XMM registers), and nothing here uses x87 or AVX.

/// One 16-bit stereo frame as it sits in a packet.
pub type PcmFrame = [i16; 2];
/// One engine frame (`sb_ring::Frame`).
pub type FloatFrame = [f32; 2];

/// Frames converted per chunk: the scratch buffer lives on the stack (2 KiB of f32).
pub const CHUNK_FRAMES: usize = 256;

/// i16 → f32 in [-1, 1).
#[must_use]
pub fn to_float(s: i16) -> f32 {
    f32::from(s) / 32768.0
}

/// f32 → i16: the inverse of [`to_float`] (scale 32768), rounded to nearest and saturated
/// to the i16 range, so 1.0 gives 32767 and -1.0 gives -32768. NaN becomes 0.
#[must_use]
pub fn to_pcm(x: f32) -> i16 {
    if x.is_nan() {
        return 0;
    }
    let v = x.clamp(-1.0, 1.0) * 32768.0;
    // Round half away from zero (core has no f32::round); `as` saturates 32768.0 to 32767.
    (if v >= 0.0 { v + 0.5 } else { v - 0.5 }) as i16
}

/// Convert `src` packet frames into `dst` engine frames (same length).
pub fn pcm_to_float(src: &[PcmFrame], dst: &mut [FloatFrame]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d = [to_float(s[0]), to_float(s[1])];
    }
}

/// Convert `src` engine frames into `dst` packet frames (same length).
pub fn float_to_pcm(src: &[FloatFrame], dst: &mut [PcmFrame]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d = [to_pcm(s[0]), to_pcm(s[1])];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_scale_and_zero() {
        assert_eq!(to_float(0), 0.0);
        assert_eq!(to_float(i16::MIN), -1.0);
        assert!(to_float(i16::MAX) < 1.0);
        assert_eq!(to_pcm(0.0), 0);
        assert_eq!(to_pcm(1.0), 32767);
        assert_eq!(to_pcm(-1.0), -32768);
    }

    #[test]
    fn out_of_range_and_nan_are_safe() {
        assert_eq!(to_pcm(7.5), 32767);
        assert_eq!(to_pcm(-7.5), -32768);
        assert_eq!(to_pcm(f32::INFINITY), 32767);
        assert_eq!(to_pcm(f32::NEG_INFINITY), -32768);
        assert_eq!(to_pcm(f32::NAN), 0);
    }

    #[test]
    fn round_trip_is_exact() {
        for s in i16::MIN..=i16::MAX {
            assert_eq!(to_pcm(to_float(s)), s);
        }
    }

    #[test]
    fn rounds_to_nearest() {
        assert_eq!(to_pcm(0.4 / 32768.0), 0);
        assert_eq!(to_pcm(0.6 / 32768.0), 1);
        assert_eq!(to_pcm(-0.6 / 32768.0), -1);
    }

    #[test]
    fn slices_convert_frame_by_frame() {
        let pcm = [[16384i16, -16384], [0, 32767]];
        let mut f = [[0.0f32; 2]; 2];
        pcm_to_float(&pcm, &mut f);
        assert_eq!(f[0], [0.5, -0.5]);
        let mut back = [[0i16; 2]; 2];
        float_to_pcm(&f, &mut back);
        assert_eq!(back[0], [16384, -16384]);
        assert_eq!(back[1][1], 32767);
    }
}
