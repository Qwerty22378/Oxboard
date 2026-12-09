//! KS / audio constants and the one wave format every endpoint exposes.
//!
//! Hand-written instead of bindgen'd: ks.h / ksmedia.h / mmreg.h aren't in
//! wdk-sys, and this is all D3 needs. The layouts match the C headers:
//! KSDATAFORMAT is 8-byte aligned (it's a union with a LONGLONG), and mmreg.h
//! packs WAVEFORMATEX / WAVEFORMATEXTENSIBLE to 1 byte.

use wdk_sys::GUID;

const fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> GUID {
    GUID { Data1: d1, Data2: d2, Data3: d3, Data4: d4 }
}

/// KSCATEGORY_AUDIO {6994AD04-93EF-11D0-A3CC-00A0C9223196}
pub const KSCATEGORY_AUDIO: GUID =
    guid(0x6994_ad04, 0x93ef, 0x11d0, [0xa3, 0xcc, 0x00, 0xa0, 0xc9, 0x22, 0x31, 0x96]);

/// KSNODETYPE_SPEAKER {DFF21CE1-F70F-11D0-B917-00A0C9223196}
pub const KSNODETYPE_SPEAKER: GUID =
    guid(0xdff2_1ce1, 0xf70f, 0x11d0, [0xb9, 0x17, 0x00, 0xa0, 0xc9, 0x22, 0x31, 0x96]);

/// KSNODETYPE_MICROPHONE {DFF21BE1-F70F-11D0-B917-00A0C9223196}
pub const KSNODETYPE_MICROPHONE: GUID =
    guid(0xdff2_1be1, 0xf70f, 0x11d0, [0xb9, 0x17, 0x00, 0xa0, 0xc9, 0x22, 0x31, 0x96]);

/// KSDATAFORMAT_TYPE_AUDIO {73647561-0000-0010-8000-00AA00389B71}
pub const KSDATAFORMAT_TYPE_AUDIO: GUID =
    guid(0x7364_7561, 0x0000, 0x0010, [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71]);

/// KSDATAFORMAT_SUBTYPE_PCM {00000001-0000-0010-8000-00AA00389B71}
pub const KSDATAFORMAT_SUBTYPE_PCM: GUID =
    guid(0x0000_0001, 0x0000, 0x0010, [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71]);

/// KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {00000003-0000-0010-8000-00AA00389B71}
#[allow(dead_code)] // see endpoint_format: endpoints can't be float
pub const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    guid(0x0000_0003, 0x0000, 0x0010, [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71]);

/// KSDATAFORMAT_SPECIFIER_WAVEFORMATEX {05589F81-C356-11CE-BF01-00AA0055595A}
pub const KSDATAFORMAT_SPECIFIER_WAVEFORMATEX: GUID =
    guid(0x0558_9f81, 0xc356, 0x11ce, [0xbf, 0x01, 0x00, 0xaa, 0x00, 0x55, 0x59, 0x5a]);

const WAVE_FORMAT_EXTENSIBLE: u16 = 0xfffe;
/// KSAUDIO_SPEAKER_STEREO = SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT
const KSAUDIO_SPEAKER_STEREO: u32 = 0x3;

#[repr(C, align(8))]
pub struct KsDataFormat {
    pub format_size: u32,
    pub flags: u32,
    pub sample_size: u32,
    pub reserved: u32,
    pub major_format: GUID,
    pub sub_format: GUID,
    pub specifier: GUID,
}

#[repr(C, packed)]
pub struct WaveFormatEx {
    pub format_tag: u16,
    pub channels: u16,
    pub samples_per_sec: u32,
    pub avg_bytes_per_sec: u32,
    pub block_align: u16,
    pub bits_per_sample: u16,
    pub cb_size: u16,
}

#[repr(C, packed)]
pub struct WaveFormatExtensible {
    pub format: WaveFormatEx,
    pub valid_bits_per_sample: u16,
    pub channel_mask: u32,
    pub sub_format: GUID,
}

/// KSDATAFORMAT_WAVEFORMATEXTENSIBLE
#[repr(C)]
pub struct KsDataFormatWaveFormatExtensible {
    pub data_format: KsDataFormat,
    pub wave_format_ext: WaveFormatExtensible,
}

// Same sizes as the C structs.
const _: () = assert!(core::mem::size_of::<KsDataFormat>() == 64);
const _: () = assert!(core::mem::size_of::<WaveFormatEx>() == 18);
const _: () = assert!(core::mem::size_of::<WaveFormatExtensible>() == 40);
const _: () = assert!(core::mem::size_of::<KsDataFormatWaveFormatExtensible>() == 104);

/// The one format every circuit exposes, render and capture alike: 48 kHz stereo 16-bit PCM.
/// A cable's loopback copies raw bytes, so both of its circuits must use exactly this.
///
/// Not float32, although the engine's ring is f32 (`sb_ring::Frame`): Windows' endpoint
/// builder makes no audio endpoint for a pin whose only format is IEEE float (tried
/// 2026-12-05: the children ran, their KS interfaces stayed unlinked, no endpoints). The
/// driver converts between the two in the timer pass (pcm.rs).
#[must_use]
pub const fn endpoint_format() -> KsDataFormatWaveFormatExtensible {
    const _: () = assert!(sb_ring::SAMPLE_RATE == 48_000 && sb_ring::CHANNELS == 2);
    wave_format(48_000, 2, 16, KSDATAFORMAT_SUBTYPE_PCM)
}

/// PCM, `channels` x `bits` @ `rate`, as a KSDATAFORMAT_WAVEFORMATEXTENSIBLE.
#[must_use]
#[allow(dead_code)] // other formats, later
pub const fn pcm_format(rate: u32, channels: u16, bits: u16) -> KsDataFormatWaveFormatExtensible {
    wave_format(rate, channels, bits, KSDATAFORMAT_SUBTYPE_PCM)
}

/// `channels` x `bits` @ `rate` of `subtype` (PCM or IEEE float), as a
/// KSDATAFORMAT_WAVEFORMATEXTENSIBLE.
/// Same fields CircuitHelper.cpp:AllocateFormat fills in.
#[must_use]
const fn wave_format(rate: u32, channels: u16, bits: u16, subtype: GUID) -> KsDataFormatWaveFormatExtensible {
    let block_align = channels * (bits / 8);
    // Fits: 104, checked above.
    #[allow(clippy::cast_possible_truncation)]
    let format_size = core::mem::size_of::<KsDataFormatWaveFormatExtensible>() as u32;
    // cbSize = sizeof(WAVEFORMATEXTENSIBLE) - sizeof(WAVEFORMATEX) = 22.
    #[allow(clippy::cast_possible_truncation)]
    let cb_size = (core::mem::size_of::<WaveFormatExtensible>()
        - core::mem::size_of::<WaveFormatEx>()) as u16;

    KsDataFormatWaveFormatExtensible {
        data_format: KsDataFormat {
            format_size,
            flags: 0,
            sample_size: block_align as u32,
            reserved: 0,
            major_format: KSDATAFORMAT_TYPE_AUDIO,
            sub_format: subtype,
            specifier: KSDATAFORMAT_SPECIFIER_WAVEFORMATEX,
        },
        wave_format_ext: WaveFormatExtensible {
            format: WaveFormatEx {
                format_tag: WAVE_FORMAT_EXTENSIBLE,
                channels,
                samples_per_sec: rate,
                avg_bytes_per_sec: rate * block_align as u32,
                block_align,
                bits_per_sample: bits,
                cb_size,
            },
            valid_bits_per_sample: bits,
            channel_mask: KSAUDIO_SPEAKER_STEREO,
            sub_format: subtype,
        },
    }
}
